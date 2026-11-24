// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {Math} from "@openzeppelin/contracts/utils/math/Math.sol";
import {IAggregatorV3} from "./USD8PriceOracle.sol";

/// @dev Uniswap V3 pool oracle surface (core pool, non-upgradeable).
interface IUniswapV3PoolOracle {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function fee() external view returns (uint24);
    function slot0()
        external
        view
        returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
    function observations(uint256 index)
        external
        view
        returns (uint32 blockTimestamp, int56 tickCumulative, uint160 secondsPerLiquidityCumulativeX128, bool initialized);
    function observe(uint32[] calldata secondsAgos)
        external
        view
        returns (int56[] memory tickCumulatives, uint160[] memory secondsPerLiquidityCumulativeX128s);
}

interface IUniswapV3FactoryGetPool {
    function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address);
}

interface IOwnedFeed {
    function owner() external view returns (address);
}

interface IStakedPendle {
    function PENDLE() external view returns (address);
}

/// @title sPENDLE oracle for USD8: conversion rate + PENDLE/USD price in one contract
/// @notice Listed as both the conversion and the underlying price oracle of sPENDLE:
///             editInsuredToken(sPENDLE, bps, this, this, abi.encodeCall(this.rate, ()))
///
///         1. `rate()` — sPENDLE → PENDLE conversion (opens incidents). sPENDLE (Pendle StakedPendle,
///            Ethereum 0x9999…4144) has no exchange-rate getter: it is minted 1:1 on stake and
///            redeemed 1:1 after a cooldown (or instantly minus a fee). The rate is the PENDLE actually
///            held per sPENDLE, capped at 1:
///                rate = min(1e18, PENDLE.balanceOf(sPENDLE) × 1e18 / sPENDLE.totalSupply())
///            It falls on a PENDLE drain, a malicious upgrade moving PENDLE out, or sPENDLE minted
///            without PENDLE. It does not see Pendle governance raising the cooldown/fee (backing stays
///            intact). Capped because cooldown burns sPENDLE before the PENDLE leaves, so the raw ratio
///            sits above 1 and would fall back (a false drop) when cooldowns finalize; the cost is that
///            a drain first eats that buffer. Never 0 (settlement rejects a zero ratio).
///
///         2. `latestRoundData()` — PENDLE / USD (sizes payouts only). Ethereum has no Chainlink
///            PENDLE/USD push feed, so the price is the deepest PENDLE market's time-weighted price
///            times Chainlink ETH/USD:
///                answer = min(TWAP_short, TWAP_long) [WETH per PENDLE] × ETH/USD
///            TWAP_short is the last SHORT_WINDOW; TWAP_long is the last LONG_WINDOW, shortened to the
///            pool's oldest stored observation when its history is shorter. Taking the
///            lower of the two means a pump must be held for the whole long window before it raises the
///            answer, while a real crash shows within the short window. Settlement then takes the median
///            of 24 hourly readings over the last day of the claim window.
/// @dev Pool history: the pool's observation ring must be raised to ≥1,000 slots
///      (`increaseObservationCardinalityNext(1000)`) before listing. Anyone can overwrite one slot per
///      block at ~gas cost, so the ring size sets the shortest history an attacker can force:
///      1,000 slots × 12 s ≈ 3.3 h (100 slots would let it fall below SHORT_WINDOW and revert).
///      Immutable, no admin. Inputs are a Uniswap V3 core pool (non-upgradeable), a Chainlink proxy
///      whose owner is checked at deployment, and sPENDLE/PENDLE balance reads. Calls against an
///      archive block read that block's state, which is what USD8 settlement does. Round metadata
///      (roundId, startedAt, updatedAt, answeredInRound) is the ETH/USD feed's, so the consumer's
///      staleness check applies to the only input that can go stale.
contract SPendleOracle is IAggregatorV3 {
    uint8 public constant DECIMALS = 8;
    uint32 public constant SHORT_WINDOW = 30 minutes;
    uint32 public constant LONG_WINDOW = 24 hours;
    uint256 private constant WAD = 1e18;
    uint256 private constant RAY = 1e27;
    /// @dev 1.0001 in RAY: the Uniswap V3 price step per tick.
    uint256 private constant TICK_BASE_RAY = 1.0001e27;
    /// @dev Uniswap V3 MAX_TICK; mean ticks are always within ±MAX_TICK.
    int256 private constant MAX_TICK = 887_272;

    IERC20 public immutable SPENDLE;
    IUniswapV3PoolOracle public immutable POOL;
    IAggregatorV3 public immutable ETH_USD;
    address public immutable PENDLE;
    address public immutable WETH;

    error InvalidConfig();
    error TickOutOfRange(int256 tick);
    error InvalidEthUsdAnswer(int256 answer);
    error InvalidEthUsdRound();
    error InsufficientPoolHistory(uint256 oldestObservationAge);
    error HistoricalRoundUnsupported(uint80 roundId);

    struct Config {
        address sPendle;
        address pool;
        address factory;
        address pendle;
        address weth;
        address ethUsdFeed;
        address chainlinkFeedOwner;
    }

    constructor(Config memory c) {
        if (
            c.sPendle == address(0) || c.pool == address(0) || c.factory == address(0) || c.pendle == address(0) || c.weth == address(0)
                || c.ethUsdFeed == address(0) || c.pendle == c.weth
        ) revert InvalidConfig();

        // sPENDLE must stake exactly this PENDLE.
        if (IStakedPendle(c.sPendle).PENDLE() != c.pendle) revert InvalidConfig();

        IUniswapV3PoolOracle pool = IUniswapV3PoolOracle(c.pool);
        address t0 = pool.token0();
        address t1 = pool.token1();
        // PENDLE must be token0 (true on Ethereum: 0x8085… < 0xC02a…), so the pool price is WETH per PENDLE.
        if (t0 != c.pendle || t1 != c.weth) revert InvalidConfig();
        // The pool must be the factory's canonical pool for this pair and fee, not a look-alike.
        if (IUniswapV3FactoryGetPool(c.factory).getPool(c.pendle, c.weth, pool.fee()) != c.pool) {
            revert InvalidConfig();
        }
        // Genuine Chainlink feed with 8 decimals (the answer inherits them).
        if (IOwnedFeed(c.ethUsdFeed).owner() != c.chainlinkFeedOwner) revert InvalidConfig();
        if (IAggregatorV3(c.ethUsdFeed).decimals() != DECIMALS) revert InvalidConfig();

        SPENDLE = IERC20(c.sPendle);
        POOL = pool;
        ETH_USD = IAggregatorV3(c.ethUsdFeed);
        PENDLE = c.pendle;
        WETH = c.weth;
    }

    // ─────────────────────────── Conversion: sPENDLE → PENDLE ───────────────────────────

    /// @notice PENDLE held per sPENDLE in WAD, capped at 1e18, never zero.
    function rate() external view returns (uint256) {
        uint256 supply = SPENDLE.totalSupply();
        if (supply == 0) return WAD;
        uint256 r = Math.mulDiv(IERC20(PENDLE).balanceOf(address(SPENDLE)), WAD, supply);
        if (r >= WAD) return WAD;
        return r == 0 ? 1 : r;
    }

    // ─────────────────────────── AggregatorV3: PENDLE / USD ───────────────────────────

    function decimals() external pure returns (uint8) {
        return DECIMALS;
    }

    function description() external pure returns (string memory) {
        return "PENDLE / USD (min of 30m and up-to-24h Uniswap V3 PENDLE/WETH TWAP x Chainlink ETH/USD)";
    }

    function version() external pure returns (uint256) {
        return 1;
    }

    function latestRoundData()
        public
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        int256 ethUsd;
        (roundId, ethUsd, startedAt, updatedAt, answeredInRound) = ETH_USD.latestRoundData();
        if (ethUsd <= 0) revert InvalidEthUsdAnswer(ethUsd);
        if (updatedAt == 0 || startedAt == 0 || updatedAt > block.timestamp) revert InvalidEthUsdRound();

        (uint256 pendleInWeth,,) = twapInputs();
        uint256 price = Math.mulDiv(pendleInWeth, uint256(ethUsd), WAD);
        // Settlement rejects a zero answer; a (near-)total collapse reports the smallest unit.
        answer = int256(price == 0 ? 1 : price);
    }

    function getRoundData(uint80 requestedRoundId)
        external
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        (roundId, answer, startedAt, updatedAt, answeredInRound) = latestRoundData();
        if (requestedRoundId != roundId) revert HistoricalRoundUnsupported(requestedRoundId);
    }

    // ─────────────────────────── Inputs (public for monitoring) ───────────────────────────

    /// @notice WETH per PENDLE (WAD) used by the answer, plus both TWAPs and the long window applied.
    /// @return price min(shortTwap, longTwap)
    /// @return shortTwap SHORT_WINDOW time-weighted price (WAD)
    /// @return longWindow seconds actually used for the long TWAP (≤ LONG_WINDOW)
    function twapInputs() public view returns (uint256 price, uint256 shortTwap, uint256 longWindow) {
        longWindow = Math.min(LONG_WINDOW, oldestObservationAge());
        if (longWindow < SHORT_WINDOW) revert InsufficientPoolHistory(longWindow);
        shortTwap = _twapPrice(SHORT_WINDOW);
        uint256 longTwap = longWindow == SHORT_WINDOW ? shortTwap : _twapPrice(uint32(longWindow));
        price = Math.min(shortTwap, longTwap);
    }

    /// @notice Seconds since the pool's oldest stored observation (how far back `observe` can reach).
    function oldestObservationAge() public view returns (uint256) {
        (,, uint16 index, uint16 cardinality,,,) = POOL.slot0();
        if (cardinality == 0) return 0;
        (uint32 ts,,, bool initialized) = POOL.observations((uint256(index) + 1) % cardinality);
        // The ring buffer has not wrapped yet: slot 0 is the oldest.
        if (!initialized) (ts,,,) = POOL.observations(0);
        return block.timestamp - ts;
    }

    // ─────────────────────────── Math ───────────────────────────

    /// @dev Time-weighted WETH per PENDLE (WAD) over the last `window` seconds.
    function _twapPrice(uint32 window) internal view returns (uint256) {
        uint32[] memory ago = new uint32[](2);
        ago[0] = window;
        (int56[] memory cum,) = POOL.observe(ago);
        int256 delta = int256(cum[1]) - int256(cum[0]);
        int256 meanTick = delta / int256(uint256(window));
        // Round toward negative infinity, as Uniswap's OracleLibrary does.
        if (delta < 0 && delta % int256(uint256(window)) != 0) meanTick--;
        // Pool price is token1 per token0 = WETH per PENDLE; both have 18 decimals.
        return tickToPriceWad(meanTick);
    }

    /// @notice 1.0001^tick in WAD, rounded down.
    /// @dev Square-and-multiply in RAY. For negative ticks the power is rounded UP before inverting so
    ///      the result still rounds down. Relative error is far below 1e-18 for |tick| ≤ MAX_TICK.
    function tickToPriceWad(int256 tick) public pure returns (uint256) {
        if (tick > MAX_TICK || tick < -MAX_TICK) revert TickOutOfRange(tick);
        bool negative = tick < 0;
        uint256 n = uint256(negative ? -tick : tick);
        Math.Rounding r = negative ? Math.Rounding.Ceil : Math.Rounding.Floor;
        uint256 result = RAY;
        uint256 base = TICK_BASE_RAY;
        while (n != 0) {
            if (n & 1 == 1) result = Math.mulDiv(result, base, RAY, r);
            n >>= 1;
            if (n != 0) base = Math.mulDiv(base, base, RAY, r);
        }
        // RAY result → WAD price; negative: 1 / result.
        return negative ? Math.mulDiv(RAY, WAD, result) : result / 1e9;
    }
}
