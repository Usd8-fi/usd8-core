// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {SPendleOracle} from "../src/oracles/SPendleOracle.sol";

/// @dev Uniswap V3 pool double. Tick cumulatives are piecewise: `tickNow` for the last
///      `recentSeconds`, `tickBefore` earlier. Ring-buffer state is set directly.
contract MockV3Pool {
    address public token0;
    address public token1;
    uint24 public fee = 3000;
    int24 public tickBefore;
    int24 public tickNow;
    uint32 public recentSeconds;
    uint16 public index;
    uint16 public cardinality = 1;
    mapping(uint256 => uint32) public obsTs;
    mapping(uint256 => bool) public obsInit;

    constructor(address t0, address t1) {
        token0 = t0;
        token1 = t1;
    }

    function setTicks(int24 before_, int24 now_, uint32 recent) external {
        tickBefore = before_;
        tickNow = now_;
        recentSeconds = recent;
    }

    function setRing(uint16 idx, uint16 card, uint256 slot, uint32 ts, bool init) external {
        index = idx;
        cardinality = card;
        obsTs[slot] = ts;
        obsInit[slot] = init;
    }

    function slot0() external view returns (uint160, int24, uint16, uint16, uint16, uint8, bool) {
        return (0, tickNow, index, cardinality, cardinality, 0, true);
    }

    function observations(uint256 i) external view returns (uint32, int56, uint160, bool) {
        return (obsTs[i], 0, 0, obsInit[i]);
    }

    /// @dev Cumulative at "secondsAgo" relative to an origin far in the past.
    function _cum(uint32 secondsAgo) internal view returns (int56) {
        // cumulative(now) := 0; going back subtracts tick × time.
        if (secondsAgo <= recentSeconds) return -int56(tickNow) * int56(uint56(secondsAgo));
        return -int56(tickNow) * int56(uint56(recentSeconds))
            - int56(tickBefore) * int56(uint56(secondsAgo - recentSeconds));
    }

    function observe(uint32[] calldata ago) external view returns (int56[] memory c, uint160[] memory s) {
        c = new int56[](ago.length);
        s = new uint160[](ago.length);
        for (uint256 i; i < ago.length; ++i) {
            c[i] = _cum(ago[i]);
        }
    }
}

contract MockFactory {
    address public pool;

    function set(address p) external {
        pool = p;
    }

    function getPool(address, address, uint24) external view returns (address) {
        return pool;
    }
}

contract MockFeed {
    address public owner;
    uint8 public decimals = 8;
    int256 public answer = 2000e8;
    uint256 public updatedAt;

    constructor(address o) {
        owner = o;
        updatedAt = block.timestamp;
    }

    function set(int256 a, uint256 u) external {
        answer = a;
        updatedAt = u;
    }

    function setDecimals(uint8 d) external {
        decimals = d;
    }

    function latestRoundData() external view returns (uint80, int256, uint256, uint256, uint80) {
        return (7, answer, updatedAt, updatedAt, 7);
    }
}

contract MockERC20 {
    mapping(address => uint256) public balanceOf;
    uint256 public totalSupply;

    function setBalance(address a, uint256 v) external {
        balanceOf[a] = v;
    }

    function setSupply(uint256 v) external {
        totalSupply = v;
    }
}

contract MockSPendle is MockERC20 {
    address public PENDLE;

    constructor(address p) {
        PENDLE = p;
    }
}

contract SPendleOracleTest is Test {
    address constant PENDLE = address(0x1000); // < WETH so PENDLE is token0, like mainnet
    address constant WETH = address(0x2000);
    address constant CL_OWNER = address(0xC1);
    /// @dev 1.0001^-71689 × $2000 in 1e8 (≈ $1.54).
    uint256 constant BASE_USD = uint256(770445546304816) * 2000e8 / 1e18;

    MockV3Pool pool;
    MockFactory factory;
    MockFeed eth;
    MockSPendle sp;
    SPendleOracle oracle;

    function setUp() public {
        vm.warp(100 days);
        pool = new MockV3Pool(PENDLE, WETH);
        factory = new MockFactory();
        factory.set(address(pool));
        eth = new MockFeed(CL_OWNER);
        sp = new MockSPendle(PENDLE);
        // Plenty of history: ring wrapped, oldest observation 3 days ago.
        pool.setRing(5, 100, 6, uint32(block.timestamp - 3 days), true);
        oracle = _deploy(address(pool));
    }

    function _deploy(address p) internal returns (SPendleOracle) {
        return new SPendleOracle(
            SPendleOracle.Config({
                sPendle: address(sp), pool: p, factory: address(factory), pendle: PENDLE, weth: WETH, ethUsdFeed: address(eth), chainlinkFeedOwner: CL_OWNER
            })
        );
    }

    function _answer() internal view returns (uint256) {
        (, int256 a,,,) = oracle.latestRoundData();
        return uint256(a);
    }

    // ── tick math ──

    function test_TickToPriceMatchesHighPrecisionReference() public view {
        assertEq(oracle.tickToPriceWad(0), 1e18);
        assertEq(oracle.tickToPriceWad(1), 1.0001e18);
        assertApproxEqRel(oracle.tickToPriceWad(-1), 999900009999000099, 1e6);
        assertApproxEqRel(oracle.tickToPriceWad(100), 1010049662092876568, 1e6);
        assertApproxEqRel(oracle.tickToPriceWad(-100), 990050328741209481, 1e6);
        assertApproxEqRel(oracle.tickToPriceWad(-71689), 770445546304816, 1e6);
        assertApproxEqRel(oracle.tickToPriceWad(71689), 1297950263709309587598, 1e6);
        assertApproxEqRel(oracle.tickToPriceWad(200000), 484680305025733588332716006, 1e6);
        assertApproxEqRel(oracle.tickToPriceWad(-200000), 2063215669, 1e6);
        assertApproxEqRel(
            oracle.tickToPriceWad(887272), 340256786836388094050805785052946541066751507546701582068, 1e6
        );
    }

    function test_TickToPriceNeverRoundsUp() public view {
        // Floor results: never above the exact value.
        assertLe(oracle.tickToPriceWad(-1), 999900009999000099);
        assertLe(oracle.tickToPriceWad(-71689), 770445546304816);
        assertLe(oracle.tickToPriceWad(100), 1010049662092876568);
    }

    function testFuzz_TickToPriceMonotonic(int24 t) public view {
        int256 tick = bound(int256(t), -887271, 887271);
        assertGe(oracle.tickToPriceWad(tick + 1), oracle.tickToPriceWad(tick));
    }

    // ── answer ──

    function test_SteadyPriceTimesEthUsd() public {
        pool.setTicks(-71689, -71689, 1 days);
        uint256 expected = BASE_USD;
        assertApproxEqRel(_answer(), expected, 1e9);
    }

    function test_PumpInLastHalfHourIsIgnoredByLongWindow() public {
        // Price 4x higher (tick +13863) for the last 30 minutes only.
        pool.setTicks(-71689, -71689 + 13863, 30 minutes);
        (uint256 price, uint256 shortTwap,) = oracle.twapInputs();
        assertGt(shortTwap, price * 3, "short window sees the pump");
        // Answer follows the long TWAP: 23.5h at base + 0.5h at 4x ≈ 1.06x, not 4x.
        assertLt(_answer(), BASE_USD * 11 / 10);
    }

    function test_CrashShowsThroughShortWindow() public {
        // Price fell to a quarter 30 minutes ago.
        pool.setTicks(-71689, -71689 - 13863, 30 minutes);
        uint256 quarter = BASE_USD / 4;
        assertApproxEqRel(_answer(), quarter, 1e15);
    }

    function test_RejectsPendleAsToken1() public {
        MockV3Pool p2 = new MockV3Pool(WETH, PENDLE);
        factory.set(address(p2));
        vm.expectRevert(SPendleOracle.InvalidConfig.selector);
        _deploy(address(p2));
    }

    function test_LongWindowShortensToAvailableHistory() public {
        pool.setRing(5, 100, 6, uint32(block.timestamp - 2 hours), true);
        pool.setTicks(-71689, -71689, 1 days);
        (,, uint256 w) = oracle.twapInputs();
        assertEq(w, 2 hours);
    }

    function test_UnwrappedRingUsesSlotZero() public {
        pool.setRing(5, 100, 6, 0, false);
        pool.setRing(5, 100, 0, uint32(block.timestamp - 5 hours), true);
        pool.setTicks(-71689, -71689, 1 days);
        (,, uint256 w) = oracle.twapInputs();
        assertEq(w, 5 hours);
    }

    function test_RevertsWhenHistoryShorterThanShortWindow() public {
        pool.setRing(5, 100, 6, uint32(block.timestamp - 29 minutes), true);
        vm.expectRevert(abi.encodeWithSelector(SPendleOracle.InsufficientPoolHistory.selector, 29 minutes));
        oracle.latestRoundData();
    }

    function test_RoundMetadataIsEthUsdFeeds() public {
        pool.setTicks(-71689, -71689, 1 days);
        eth.set(2000e8, block.timestamp - 3000);
        (uint80 id, , uint256 s, uint256 u, uint80 ans) = oracle.latestRoundData();
        assertEq(id, 7);
        assertEq(ans, 7);
        assertEq(u, block.timestamp - 3000);
        assertEq(s, block.timestamp - 3000);
        (id,,,,) = oracle.getRoundData(7);
        vm.expectRevert(abi.encodeWithSelector(SPendleOracle.HistoricalRoundUnsupported.selector, uint80(6)));
        oracle.getRoundData(6);
    }

    function test_RejectsBadEthUsd() public {
        pool.setTicks(-71689, -71689, 1 days);
        eth.set(0, block.timestamp);
        vm.expectRevert(abi.encodeWithSelector(SPendleOracle.InvalidEthUsdAnswer.selector, int256(0)));
        oracle.latestRoundData();
        eth.set(2000e8, block.timestamp + 1);
        vm.expectRevert(SPendleOracle.InvalidEthUsdRound.selector);
        oracle.latestRoundData();
    }

    function test_TotalCollapseReportsOneUnitNotZero() public {
        pool.setTicks(-887000, -887000, 1 days);
        assertEq(_answer(), 1);
    }

    function test_ConstructorRejects() public {
        // Look-alike pool not registered in the factory.
        MockV3Pool fake = new MockV3Pool(PENDLE, WETH);
        vm.expectRevert(SPendleOracle.InvalidConfig.selector);
        _deploy(address(fake));
        // Out-of-range tick.
        vm.expectRevert(abi.encodeWithSelector(SPendleOracle.TickOutOfRange.selector, int256(887273)));
        oracle.tickToPriceWad(887273);
        // Wrong pair.
        MockV3Pool other = new MockV3Pool(PENDLE, address(0x3000));
        factory.set(address(other));
        vm.expectRevert(SPendleOracle.InvalidConfig.selector);
        _deploy(address(other));
        factory.set(address(pool));
        // Feed not owned by Chainlink.
        MockFeed bad = new MockFeed(address(0xBAD));
        vm.expectRevert(SPendleOracle.InvalidConfig.selector);
        new SPendleOracle(
            SPendleOracle.Config({
                sPendle: address(sp), pool: address(pool), factory: address(factory), pendle: PENDLE, weth: WETH, ethUsdFeed: address(bad), chainlinkFeedOwner: CL_OWNER
            })
        );
        // sPENDLE staking a different token.
        sp = new MockSPendle(address(0x4000));
        vm.expectRevert(SPendleOracle.InvalidConfig.selector);
        _deploy(address(pool));
        sp = new MockSPendle(PENDLE);
        // Feed with other decimals.
        eth.setDecimals(18);
        vm.expectRevert(SPendleOracle.InvalidConfig.selector);
        _deploy(address(pool));
    }
}

/// @dev `rate()` against a mock PENDLE token (the pool side is irrelevant here).
contract SPendleOracleRateTest is Test {
    address constant WETH = address(type(uint160).max); // above any mock PENDLE, so PENDLE is token0
    MockERC20 pendle;
    MockSPendle sp;
    SPendleOracle oracle;

    function setUp() public {
        pendle = new MockERC20();
        sp = new MockSPendle(address(pendle));
        MockV3Pool pool = new MockV3Pool(address(pendle), WETH);
        MockFactory factory = new MockFactory();
        factory.set(address(pool));
        MockFeed eth = new MockFeed(address(0xC1));
        oracle = new SPendleOracle(
            SPendleOracle.Config({
                sPendle: address(sp),
                pool: address(pool),
                factory: address(factory),
                pendle: address(pendle),
                weth: WETH,
                ethUsdFeed: address(eth),
                chainlinkFeedOwner: address(0xC1)
            })
        );
    }

    function _set(uint256 held, uint256 supply) internal {
        pendle.setBalance(address(sp), held);
        sp.setSupply(supply);
    }

    function test_FullyBackedIsOne() public {
        _set(100e18, 100e18);
        assertEq(oracle.rate(), 1e18);
    }

    function test_CooldownSurplusIsCapped() public {
        // 30% of holders in cooldown: burned sPENDLE, PENDLE still held.
        _set(100e18, 70e18);
        assertEq(oracle.rate(), 1e18);
    }

    function test_DrainLowersRate() public {
        _set(60e18, 100e18);
        assertEq(oracle.rate(), 0.6e18);
    }

    function test_InfiniteMintLowersRate() public {
        _set(100e18, 1000e18);
        assertEq(oracle.rate(), 0.1e18);
    }

    function test_TotalDrainIsOneWeiNotZero() public {
        _set(0, 100e18);
        assertEq(oracle.rate(), 1);
    }

    function test_ZeroSupplyIsOne() public {
        _set(5e18, 0);
        assertEq(oracle.rate(), 1e18);
    }

    function test_ListingCalldataSelector() public view {
        assertEq(abi.encodeCall(oracle.rate, ()), abi.encodeWithSignature("rate()"));
    }
}
