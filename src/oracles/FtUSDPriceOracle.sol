// SPDX-License-Identifier: BUSL-1.1

//  __  __   ______   ______   ______
// /_/\/_/\ /_____/\ /_____/\ /_____/\
// \:\ \:\ \\::::_\/_\:::_ \ \\:::_:\ \
//  \:\ \:\ \\: \/___/\\:\ \ \ \\:\_\:\ \
//   \:\ \:\ \\_::._\:\\:\ \ \ \\::__:\ \
//    \:\_\:\ \ /____\:\\:\\/.:| |\:\_\:\ \
//     \_____\/ \_____\/ \____/_/ \_____\/
pragma solidity 0.8.28;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IERC20Metadata} from "@openzeppelin/contracts/token/ERC20/extensions/IERC20Metadata.sol";
import {Math} from "@openzeppelin/contracts/utils/math/Math.sol";
import {SafeCast} from "@openzeppelin/contracts/utils/math/SafeCast.sol";
import {IAggregatorV3} from "./USD8PriceOracle.sol";

/// @dev Flying Tulip MintAndRedeem (Ethereum 0xAa48…D23C). Struct mirrors `collateralInfo`.
interface IFtUSDMintAndRedeem {
    struct CollateralInfo {
        address yieldWrapper;
        uint8 decimals;
        bool enabled;
        uint16 mintFeeBps;
        uint16 redeemFeeBps;
        uint256 maxValueFtUSD;
        uint256 mintPriceHardcapWad;
        uint256 totalIn;
        uint256 totalOut;
        uint256 totalFtUSDBurned;
        uint256 totalFtUSDMinted;
    }

    function collateralCount() external view returns (uint256);
    function collateralAt(uint256 index) external view returns (address);
    function collateralInfo(address collateralToken) external view returns (CollateralInfo memory);
    function oracle() external view returns (address);
}

/// @dev Flying Tulip OracleRouterChainlink. Only the aggregator address is used.
interface IFtOracleRouter {
    function priceFeed(address asset)
        external
        view
        returns (
            address agg,
            uint256 lastGoodPriceWad,
            uint32 heartbeat,
            uint16 deviationBps,
            bool enabled,
            bool fallbackOnStale
        );
}

/// @dev Flying Tulip ftYieldWrapperV2. `valueOfCapital()` = idle + Σ strategy capital, in token units.
interface IFtYieldWrapper {
    function valueOfCapital() external view returns (uint256);
    function totalSupply() external view returns (uint256);
    function balanceOf(address account) external view returns (uint256);
}

/// @dev Flying Tulip FtUSDCore: the only ftUSD minter; `totalDebt()` = Σ module debt.
interface IFtUSDCore {
    function totalDebt() external view returns (uint256);
    function ftUSD() external view returns (address);
}

/// @dev Curve StableSwap-NG two-coin pool. `price_oracle(0)` = EMA price of coin 1 in coin 0 (WAD).
interface ICurveStableSwapNG {
    function coins(uint256 index) external view returns (address);
    function price_oracle(uint256 index) external view returns (uint256);
    function balances(uint256 index) external view returns (uint256);
}

interface IOwnedFeed {
    function owner() external view returns (address);
}

/// @title ftUSD / USD Price Oracle
/// @notice AggregatorV3-compatible ftUSD/USD price for USD8 settlement, equal to the lowest of:
///         1. the issuer's ftUSD/USD feed (mint/redeem quote; ignores backing);
///         2. an on-chain NAV: Σ MintAndRedeem collateral (idle + wrapper share of
///            `valueOfCapital()`) × that coin's Chainlink USD price, divided by
///            max(ftUSD supply, FtUSDCore debt);
///         3. the Curve ftUSD/USDC EMA (`price_oracle`) × Chainlink USDC/USD, used only
///            while the pool holds at least `MIN_CURVE_LIQUIDITY` (ftUSD + USDC),
///         then capped at $1.00. Taking the minimum means no single input can raise the
///         price, and the cap means USD8 never values ftUSD above par.
/// @dev Liveness: any one input may fail without blocking settlement. The issuer feed is
///      optional; at least one backing-aware input (NAV or Curve) must succeed, otherwise
///      the oracle reverts (fail closed). A genuine zero backing returns 1 (1e-8 USD) rather
///      than 0, so settlement still resolves with dust-valued claims instead of reverting.
///      The issuer feed is skipped once older than `MAX_FEED_AGE`, so a frozen-but-live feed
///      cannot drag round metadata past the consumer's staleness limit.
///
///      Gas: each input runs in a gas-capped self-call, so a gas-burning issuer contract can
///      only disable the input it sits in. The caller must supply at least `MIN_CALL_GAS`
///      plus ~5k for dispatch (USD8 settlement uses the RPC default, far above this);
///      below that the oracle reverts rather than silently dropping an input that ran out
///      of gas (which could otherwise remove a lower price from the minimum).
///
///      NAV collateral pricing reads each collateral's aggregator address from the issuer's
///      router, but calls that aggregator directly, bypassing the router's owner-set
///      "last good price", deviation clamp and stale fallback. The aggregator must be owned
///      by `CHAINLINK_FEED_OWNER` (Chainlink's proxy owner); any other feed counts that
///      collateral as zero (conservative). A stale or invalid Chainlink round makes the
///      whole NAV input unavailable rather than zeroing a real asset. If any held coin was
///      counted as zero this way AND the resulting NAV is below `NAV_DISTRUST_BELOW`, NAV is
///      unavailable: the shortfall may be our missing price rather than a real loss (e.g.
///      Chainlink rotates its proxy owner, or the issuer moves major coins to its own
///      adapters), so Curve and the issuer feed price ftUSD instead of a collapsed NAV.
///      With every held coin verifiably priced, NAV is always used, however low.
///      Collateral prices are not capped per coin (volatile collateral is valued at market);
///      the final answer is still capped at $1.
///
///      Curve liveness: below `MIN_CURVE_LIQUIDITY` total pool balance (both coins, so a
///      one-sided sell-off does not hide the crash) the pool is treated as unavailable.
///      USD8 settlement takes the median of 24 hourly readings of this oracle, so moving
///      the payout price via Curve requires holding the pool off-market for 12+ hours.
///
///      Collateral is discovered live from MintAndRedeem, so newly added coins are counted
///      automatically. Assets of other FtUSDCore modules are not counted while their debt
///      is, which understates NAV (conservative). Strategy hedge legs not reflected in
///      `valueOfCapital()` (e.g. borrowed WETH vs staked wstETH) are not valued here; the
///      Curve market input is the backstop for losses the NAV does not see.
///
///      Round metadata: roundId/answeredInRound come from Chainlink USDC/USD; startedAt and
///      updatedAt are the oldest timestamp among the inputs used, so consumer staleness
///      checks cover every input. Historical consumers must call latestRoundData() at an
///      archive block; getRoundData supports only the current USDC/USD round.
contract FtUSDPriceOracle is IAggregatorV3 {
    uint8 public constant DECIMALS = 8;
    uint256 public constant ONE_USD = 1e8;
    uint256 public constant MAX_COLLATERALS = 32;
    /// @notice When any held collateral lacks a verifiable feed (counted as zero), a NAV below
    ///         this (8 decimals, $0.90) is treated as unreliable and NAV is unavailable.
    uint256 public constant NAV_DISTRUST_BELOW = 90_000_000;
    /// @notice Minimum Curve pool balance (ftUSD + USDC, 6 decimals) for the Curve input.
    uint256 public constant MIN_CURVE_LIQUIDITY = 100_000e6;
    /// @notice USD8 settlement rejects rounds older than this (maxOracleStaleness, mainnet).
    uint256 public constant SETTLEMENT_MAX_STALENESS = 36 hours;
    uint256 public constant ISSUER_GAS_LIMIT = 500_000;
    uint256 public constant NAV_GAS_LIMIT = 6_000_000;
    uint256 public constant CURVE_GAS_LIMIT = 300_000;
    /// @notice Minimum gas a caller must provide so every input gets its full cap (EIP-150 63/64).
    uint256 public constant MIN_CALL_GAS = (ISSUER_GAS_LIMIT + NAV_GAS_LIMIT + CURVE_GAS_LIMIT) * 64 / 63 + 250_000;
    uint256 private constant WAD = 1e18;
    uint8 private constant FTUSD_DECIMALS = 6;

    IAggregatorV3 public immutable ISSUER_FEED;
    IAggregatorV3 public immutable USDC_USD_FEED;
    ICurveStableSwapNG public immutable CURVE_POOL;
    /// @notice True when ftUSD is Curve coin 0 (then `price_oracle(0)` is USDC priced in ftUSD).
    bool public immutable CURVE_FTUSD_IS_COIN0;
    IFtUSDMintAndRedeem public immutable MINT_AND_REDEEM;
    IFtUSDCore public immutable FTUSD_CORE;
    IERC20 public immutable FTUSD;
    address public immutable CHAINLINK_FEED_OWNER;
    /// @notice Max age of the issuer feed and of each collateral Chainlink feed.
    uint256 public immutable MAX_FEED_AGE;

    error ZeroAddress();
    error InvalidConfig();
    error InvalidOracleAnswer(int256 answer);
    error InvalidRound(address feed);
    error StaleCollateralFeed(address feed, uint256 updatedAt);
    error StaleIssuerFeed(uint256 updatedAt);
    error NoVerifiableCollateralPrice();
    error InsufficientCurveLiquidity(uint256 balance);
    error InsufficientGas(uint256 gasLeft);
    error NoFtUSDLiabilities();
    error TooManyCollaterals(uint256 count);
    error NoBackingAwarePrice();
    error HistoricalRoundUnsupported(uint80 requestedRoundId);

    struct Config {
        address issuerFeed;
        address usdcUsdFeed;
        address curvePool;
        address mintAndRedeem;
        address ftUsdCore;
        address ftUsd;
        address usdc;
        address chainlinkFeedOwner;
        uint256 maxFeedAge;
    }

    constructor(Config memory c) {
        if (
            c.issuerFeed == address(0) || c.usdcUsdFeed == address(0) || c.curvePool == address(0)
                || c.mintAndRedeem == address(0) || c.ftUsdCore == address(0) || c.ftUsd == address(0)
                || c.usdc == address(0) || c.chainlinkFeedOwner == address(0)
        ) revert ZeroAddress();
        if (c.maxFeedAge == 0 || c.maxFeedAge >= SETTLEMENT_MAX_STALENESS) revert InvalidConfig();
        if (IAggregatorV3(c.issuerFeed).decimals() != DECIMALS) revert InvalidConfig();
        if (IAggregatorV3(c.usdcUsdFeed).decimals() != DECIMALS) revert InvalidConfig();
        if (IOwnedFeed(c.usdcUsdFeed).owner() != c.chainlinkFeedOwner) revert InvalidConfig();
        if (IERC20Metadata(c.ftUsd).decimals() != FTUSD_DECIMALS) revert InvalidConfig();
        if (IERC20Metadata(c.usdc).decimals() != FTUSD_DECIMALS) revert InvalidConfig();
        if (IFtUSDCore(c.ftUsdCore).ftUSD() != c.ftUsd) revert InvalidConfig();

        address coin0 = ICurveStableSwapNG(c.curvePool).coins(0);
        address coin1 = ICurveStableSwapNG(c.curvePool).coins(1);
        bool ftUsdIsCoin0;
        if (coin0 == c.ftUsd && coin1 == c.usdc) {
            ftUsdIsCoin0 = true;
        } else if (coin0 != c.usdc || coin1 != c.ftUsd) {
            revert InvalidConfig();
        }

        ISSUER_FEED = IAggregatorV3(c.issuerFeed);
        USDC_USD_FEED = IAggregatorV3(c.usdcUsdFeed);
        CURVE_POOL = ICurveStableSwapNG(c.curvePool);
        CURVE_FTUSD_IS_COIN0 = ftUsdIsCoin0;
        MINT_AND_REDEEM = IFtUSDMintAndRedeem(c.mintAndRedeem);
        FTUSD_CORE = IFtUSDCore(c.ftUsdCore);
        FTUSD = IERC20(c.ftUsd);
        CHAINLINK_FEED_OWNER = c.chainlinkFeedOwner;
        MAX_FEED_AGE = c.maxFeedAge;
    }

    // ─────────────────────────── AggregatorV3 ───────────────────────────

    function decimals() external pure returns (uint8) {
        return DECIMALS;
    }

    function description() external pure returns (string memory) {
        return "ftUSD / USD (min of issuer feed, NAV, Curve EMA; capped at 1)";
    }

    function version() external pure returns (uint256) {
        return 1;
    }

    function latestRoundData()
        public
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        if (gasleft() < MIN_CALL_GAS) revert InsufficientGas(gasleft());

        (roundId, updatedAt) = _usdcRoundMeta();
        answeredInRound = roundId;

        uint256 price = ONE_USD;
        bool backingAware;

        (bool ok, uint256 p, uint256 u) = _tryIssuer();
        if (ok) {
            price = Math.min(price, p);
            updatedAt = Math.min(updatedAt, u);
        }

        (ok, p, u) = _tryNav();
        if (ok) {
            price = Math.min(price, p);
            updatedAt = Math.min(updatedAt, u);
            backingAware = true;
        }

        (ok, p, u) = _tryCurve();
        if (ok) {
            price = Math.min(price, p);
            updatedAt = Math.min(updatedAt, u);
            backingAware = true;
        }

        if (!backingAware) revert NoBackingAwarePrice();
        if (price == 0) price = 1;

        answer = SafeCast.toInt256(price);
        startedAt = updatedAt;
    }

    /// @dev Only the current USDC/USD round can be served; see contract NatSpec.
    function getRoundData(uint80 requestedRoundId)
        external
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        (roundId, answer, startedAt, updatedAt, answeredInRound) = latestRoundData();
        if (requestedRoundId != roundId) revert HistoricalRoundUnsupported(requestedRoundId);
    }

    // ─────────────────────────── Inputs (each reverts when unavailable) ───────────────────────────

    /// @notice Issuer ftUSD/USD feed answer (8 decimals) and its updatedAt.
    function issuerPrice() external view returns (uint256 price, uint256 updatedAt) {
        int256 answer;
        (, answer,, updatedAt,) = ISSUER_FEED.latestRoundData();
        if (answer <= 0) revert InvalidOracleAnswer(answer);
        if (updatedAt == 0 || updatedAt > block.timestamp) revert InvalidRound(address(ISSUER_FEED));
        if (block.timestamp - updatedAt > MAX_FEED_AGE) revert StaleIssuerFeed(updatedAt);
        price = uint256(answer);
    }

    /// @notice On-chain NAV per ftUSD in USD (8 decimals) and the oldest collateral feed time used.
    function navPrice() external view returns (uint256 price, uint256 updatedAt) {
        uint256 liabilities = Math.max(FTUSD.totalSupply(), FTUSD_CORE.totalDebt());
        if (liabilities == 0) revert NoFtUSDLiabilities();

        uint256 count = MINT_AND_REDEEM.collateralCount();
        if (count > MAX_COLLATERALS) revert TooManyCollaterals(count);

        IFtOracleRouter router = IFtOracleRouter(MINT_AND_REDEEM.oracle());
        uint256 backingUsdWad;
        bool anyUnverified;
        updatedAt = type(uint256).max;

        for (uint256 i; i < count; ++i) {
            address token = MINT_AND_REDEEM.collateralAt(i);
            uint256 amount = _collateralHeld(token);
            if (amount == 0) continue;

            (address agg,,,,,) = router.priceFeed(token);
            if (!_isChainlinkFeed(agg)) {
                anyUnverified = true; // unverifiable price: counts as zero
                continue;
            }

            (uint256 usd, uint256 feedUpdatedAt) = _chainlinkUsd(agg);
            if (block.timestamp - feedUpdatedAt > MAX_FEED_AGE) {
                revert StaleCollateralFeed(agg, feedUpdatedAt);
            }
            backingUsdWad += Math.mulDiv(amount, usd * 1e10, 10 ** IERC20Metadata(token).decimals());
            if (feedUpdatedAt < updatedAt) updatedAt = feedUpdatedAt;
        }

        // backingUsdWad (18 dec) / liabilities (6 dec) → USD per ftUSD at 8 decimals.
        price = Math.mulDiv(backingUsdWad, ONE_USD, liabilities * 1e12);

        // A low NAV that may come from our missing prices is unknown, not a loss.
        if (anyUnverified && price < NAV_DISTRUST_BELOW) revert NoVerifiableCollateralPrice();

        // Nothing priced and nothing unverified means nothing held: genuine zero backing;
        // timestamp falls back to USDC/USD.
        if (updatedAt == type(uint256).max) (, updatedAt) = _usdcRoundMeta();
    }

    /// @notice Curve EMA ftUSD price in USDC × Chainlink USDC/USD (8 decimals) and USDC/USD updatedAt.
    function curvePrice() external view returns (uint256 price, uint256 updatedAt) {
        uint256 liquidity = CURVE_POOL.balances(0) + CURVE_POOL.balances(1);
        if (liquidity < MIN_CURVE_LIQUIDITY) revert InsufficientCurveLiquidity(liquidity);

        uint256 ema = CURVE_POOL.price_oracle(0);
        if (ema == 0) revert InvalidConfig();
        uint256 ftUsdInUsdcWad = CURVE_FTUSD_IS_COIN0 ? Math.mulDiv(WAD, WAD, ema) : ema;

        uint256 usdcUsd;
        (usdcUsd, updatedAt) = _chainlinkUsd(address(USDC_USD_FEED));
        price = Math.mulDiv(ftUsdInUsdcWad, usdcUsd, WAD);
    }

    /// @notice All three inputs for monitoring; `ok == false` marks an unavailable input.
    function inputs()
        external
        view
        returns (bool issuerOk, uint256 issuer, bool navOk, uint256 nav, bool curveOk, uint256 curve)
    {
        (issuerOk, issuer,) = _tryIssuer();
        (navOk, nav,) = _tryNav();
        (curveOk, curve,) = _tryCurve();
    }

    // ─────────────────────────── Internals ───────────────────────────

    function _tryIssuer() internal view returns (bool ok, uint256 price, uint256 updatedAt) {
        try this.issuerPrice{gas: ISSUER_GAS_LIMIT}() returns (uint256 p, uint256 u) {
            (ok, price, updatedAt) = (true, p, u);
        } catch {}
    }

    function _tryNav() internal view returns (bool ok, uint256 price, uint256 updatedAt) {
        try this.navPrice{gas: NAV_GAS_LIMIT}() returns (uint256 p, uint256 u) {
            (ok, price, updatedAt) = (true, p, u);
        } catch {}
    }

    function _tryCurve() internal view returns (bool ok, uint256 price, uint256 updatedAt) {
        try this.curvePrice{gas: CURVE_GAS_LIMIT}() returns (uint256 p, uint256 u) {
            (ok, price, updatedAt) = (true, p, u);
        } catch {}
    }

    /// @dev Collateral held for ftUSD by MintAndRedeem: idle balance + its pro-rata wrapper capital.
    function _collateralHeld(address token) internal view returns (uint256 amount) {
        address mintAndRedeem = address(MINT_AND_REDEEM);
        amount = IERC20(token).balanceOf(mintAndRedeem);

        address wrapper = MINT_AND_REDEEM.collateralInfo(token).yieldWrapper;
        if (wrapper == address(0)) return amount;

        uint256 shares = IFtYieldWrapper(wrapper).balanceOf(mintAndRedeem);
        if (shares == 0) return amount;
        uint256 supply = IFtYieldWrapper(wrapper).totalSupply();
        amount += Math.mulDiv(shares, IFtYieldWrapper(wrapper).valueOfCapital(), supply);
    }

    /// @dev True only for a contract whose `owner()` is Chainlink's feed-proxy owner.
    function _isChainlinkFeed(address agg) internal view returns (bool) {
        if (agg.code.length == 0) return false;
        try IOwnedFeed(agg).owner() returns (address o) {
            return o == CHAINLINK_FEED_OWNER;
        } catch {
            return false;
        }
    }

    /// @dev Validated Chainlink answer normalized to 8 decimals, plus its updatedAt.
    function _chainlinkUsd(address feed) internal view returns (uint256 price, uint256 updatedAt) {
        (uint80 roundId, int256 answer,, uint256 u, uint80 answeredInRound) = IAggregatorV3(feed).latestRoundData();
        if (answer <= 0) revert InvalidOracleAnswer(answer);
        if (answeredInRound < roundId || u == 0 || u > block.timestamp) revert InvalidRound(feed);
        uint8 d = IAggregatorV3(feed).decimals();
        price = d == DECIMALS
            ? uint256(answer)
            : (d > DECIMALS ? uint256(answer) / 10 ** (d - DECIMALS) : uint256(answer) * 10 ** (DECIMALS - d));
        updatedAt = u;
    }

    /// @dev Required USDC/USD round metadata; reverts (fail closed) if the feed is invalid.
    function _usdcRoundMeta() internal view returns (uint80 roundId, uint256 updatedAt) {
        int256 answer;
        uint80 answeredInRound;
        (roundId, answer,, updatedAt, answeredInRound) = USDC_USD_FEED.latestRoundData();
        if (answer <= 0) revert InvalidOracleAnswer(answer);
        if (answeredInRound < roundId || updatedAt == 0 || updatedAt > block.timestamp) {
            revert InvalidRound(address(USDC_USD_FEED));
        }
    }
}
