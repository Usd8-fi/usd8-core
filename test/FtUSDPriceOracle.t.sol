// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {ERC20} from "@openzeppelin/contracts/token/ERC20/ERC20.sol";
import {FtUSDPriceOracle, IFtUSDMintAndRedeem} from "../src/oracles/FtUSDPriceOracle.sol";

contract FtMockToken is ERC20 {
    uint8 private immutable _dec;

    constructor(string memory s, uint8 d) ERC20(s, s) {
        _dec = d;
    }

    function decimals() public view override returns (uint8) {
        return _dec;
    }

    function mint(address to, uint256 amount) external {
        _mint(to, amount);
    }
}

contract FtMockFeed {
    address public owner;
    uint8 public decimals;
    int256 public answer;
    uint80 public roundId = 7;
    uint80 public answeredInRound = 7;
    uint256 public updatedAt;
    bool public reverts;

    constructor(address owner_, uint8 decimals_, int256 answer_) {
        owner = owner_;
        decimals = decimals_;
        answer = answer_;
        updatedAt = block.timestamp;
    }

    function set(int256 a, uint256 u) external {
        answer = a;
        updatedAt = u;
    }

    function setReverts(bool r) external {
        reverts = r;
    }

    function setRound(uint80 r, uint80 a) external {
        roundId = r;
        answeredInRound = a;
    }

    function latestRoundData() external view returns (uint80, int256, uint256, uint256, uint80) {
        require(!reverts, "paused");
        return (roundId, answer, updatedAt, updatedAt, answeredInRound);
    }
}

contract FtMockWrapper {
    uint256 public valueOfCapital;
    uint256 public totalSupply;
    mapping(address => uint256) public balanceOf;
    bool public reverts;

    function setShares(address holder, uint256 shares, uint256 supply) external {
        balanceOf[holder] = shares;
        totalSupply = supply;
    }

    function setCapital(uint256 c) external {
        valueOfCapital = c;
    }
}

contract FtMockRouter {
    mapping(address => address) public agg;

    function setFeed(address asset, address feed) external {
        agg[asset] = feed;
    }

    function priceFeed(address asset) external view returns (address, uint256, uint32, uint16, bool, bool) {
        return (agg[asset], 0, 88_200, 0, true, false);
    }
}

contract FtMockMintAndRedeem {
    address[] public list;
    mapping(address => address) public wrapperOf;
    address public oracle;

    constructor(address router) {
        oracle = router;
    }

    function addCollateral(address token, address wrapper) external {
        list.push(token);
        wrapperOf[token] = wrapper;
    }

    function collateralCount() external view returns (uint256) {
        return list.length;
    }

    function collateralAt(uint256 i) external view returns (address) {
        return list[i];
    }

    function collateralInfo(address token) external view returns (IFtUSDMintAndRedeem.CollateralInfo memory info) {
        info.yieldWrapper = wrapperOf[token];
        info.enabled = true;
    }
}

contract FtMockCore {
    address public ftUSD;
    uint256 public totalDebt;

    constructor(address f) {
        ftUSD = f;
    }

    function setDebt(uint256 d) external {
        totalDebt = d;
    }
}

contract FtMockCurve {
    address[2] public coinList;
    uint256 public ema;
    bool public reverts;

    uint256[2] public bal = [uint256(214_000e6), uint256(94_000e6)];

    constructor(address c0, address c1, uint256 ema_) {
        coinList = [c0, c1];
        ema = ema_;
    }

    function balances(uint256 i) external view returns (uint256) {
        return bal[i];
    }

    function setBalances(uint256 b0, uint256 b1) external {
        bal = [b0, b1];
    }

    function coins(uint256 i) external view returns (address) {
        return coinList[i];
    }

    function setEma(uint256 e) external {
        ema = e;
    }

    function setReverts(bool r) external {
        reverts = r;
    }

    function price_oracle(uint256) external view returns (uint256) {
        require(!reverts, "broken");
        return ema;
    }
}

/// @dev Burns all gas it is given on any call (models a hostile issuer upgrade).
contract FtGasBomb {
    fallback() external {
        uint256 x;
        while (true) {
            x = uint256(keccak256(abi.encode(x)));
        }
    }
}

contract FtUSDPriceOracleTest is Test {
    address constant CL = address(0xC1A1);
    uint256 constant AGE = 25 hours;

    FtMockToken ftUsd;
    FtMockToken usdc;
    FtMockToken usdt;
    FtMockFeed issuer;
    FtMockFeed usdcUsd;
    FtMockFeed usdtUsd;
    FtMockWrapper usdcWrap;
    FtMockWrapper usdtWrap;
    FtMockRouter router;
    FtMockMintAndRedeem mr;
    FtMockCore core;
    FtMockCurve curve;
    FtUSDPriceOracle oracle;

    function setUp() public {
        vm.warp(1_800_000_000);
        ftUsd = new FtMockToken("ftUSD", 6);
        usdc = new FtMockToken("USDC", 6);
        usdt = new FtMockToken("USDT", 6);

        issuer = new FtMockFeed(address(0xF7), 8, 99_888_000); // $0.99888, issuer-owned
        usdcUsd = new FtMockFeed(CL, 8, 99_979_000); // $0.99979
        usdtUsd = new FtMockFeed(CL, 8, 99_885_000); // $0.99885

        router = new FtMockRouter();
        router.setFeed(address(usdc), address(usdcUsd));
        router.setFeed(address(usdt), address(usdtUsd));
        mr = new FtMockMintAndRedeem(address(router));

        // 600k USDC + 400k USDT backing, all in wrappers, against 1,000,000 ftUSD.
        usdcWrap = new FtMockWrapper();
        usdcWrap.setShares(address(mr), 600_000e6, 600_000e6);
        usdcWrap.setCapital(600_000e6);
        usdtWrap = new FtMockWrapper();
        usdtWrap.setShares(address(mr), 400_000e6, 400_000e6);
        usdtWrap.setCapital(400_000e6);
        mr.addCollateral(address(usdc), address(usdcWrap));
        mr.addCollateral(address(usdt), address(usdtWrap));

        ftUsd.mint(address(this), 1_000_000e6);
        core = new FtMockCore(address(ftUsd));
        core.setDebt(1_000_000e6);

        // ftUSD is coin 0 (as on mainnet): price_oracle(0) = USDC priced in ftUSD.
        curve = new FtMockCurve(address(ftUsd), address(usdc), 1.001e18); // ftUSD ≈ 0.999 USDC

        oracle = new FtUSDPriceOracle(_config());
    }

    function _config() internal view returns (FtUSDPriceOracle.Config memory) {
        return FtUSDPriceOracle.Config({
            issuerFeed: address(issuer),
            usdcUsdFeed: address(usdcUsd),
            curvePool: address(curve),
            mintAndRedeem: address(mr),
            ftUsdCore: address(core),
            ftUsd: address(ftUsd),
            usdc: address(usdc),
            chainlinkFeedOwner: CL,
            maxFeedAge: AGE
        });
    }

    function _answer() internal view returns (uint256) {
        (, int256 a,,,) = oracle.latestRoundData();
        return uint256(a);
    }

    // ── Composition ──

    function test_HealthyTakesLowestInput() public view {
        (bool iOk, uint256 i, bool nOk, uint256 n, bool cOk, uint256 c) = oracle.inputs();
        assertTrue(iOk && nOk && cOk);
        assertEq(i, 99_888_000);
        // NAV = (600k × 0.99979 + 400k × 0.99885) / 1M
        assertEq(n, 99_941_400);
        // Curve = (1 / 1.001) × 0.99979
        assertEq(c, uint256(1e18) * 1e18 / 1.001e18 * 99_979_000 / 1e18);
        assertEq(_answer(), c < i ? c : i);
    }

    function test_NavShortfallPullsPriceDown() public {
        usdtWrap.setCapital(0); // USDT strategy wiped out
        assertEq(_answer(), 59_987_400); // 600k × 0.99979 / 1M
    }

    function test_CappedAtOneDollar() public {
        issuer.set(105_000_000, block.timestamp);
        usdcUsd.set(101_000_000, block.timestamp);
        usdtUsd.set(101_000_000, block.timestamp);
        usdcWrap.setCapital(700_000e6);
        curve.setEma(0.9e18); // ftUSD ≈ 1.11 USDC
        assertEq(_answer(), 1e8);
    }

    function test_CollateralPriceNotCappedPerCoin() public {
        usdtUsd.set(150_000_000, block.timestamp);
        (,,, uint256 n,,) = oracle.inputs();
        assertEq(n, (600_000e6 * uint256(99_979_000) + 400_000e6 * uint256(150_000_000)) / 1_000_000e6);
        assertLe(_answer(), 1e8); // final answer still capped and min-bounded
    }

    function test_VolatileCollateralValuedAtMarket() public {
        FtMockToken weth = new FtMockToken("WETH", 18);
        router.setFeed(address(weth), address(new FtMockFeed(CL, 8, 3_000e8)));
        mr.addCollateral(address(weth), address(0));
        weth.mint(address(mr), 100e18); // $300k
        ftUsd.mint(address(this), 300_000e6);
        core.setDebt(1_300_000e6);
        (,,, uint256 n,,) = oracle.inputs();
        assertEq(n, (600_000e6 * uint256(99_979_000) + 400_000e6 * uint256(99_885_000) + 300_000e6 * 1e8) / 1_300_000e6);
    }

    function test_LiabilitiesUseLargerOfSupplyAndCoreDebt() public {
        core.setDebt(2_000_000e6);
        (,,, uint256 n,,) = oracle.inputs();
        assertEq(n, 49_970_700);
    }

    function test_NewCollateralCountedAutomatically() public {
        FtMockToken usde = new FtMockToken("USDe", 18);
        FtMockFeed usdeUsd = new FtMockFeed(CL, 8, 1e8);
        router.setFeed(address(usde), address(usdeUsd));
        FtMockWrapper w = new FtMockWrapper();
        w.setShares(address(mr), 100_000e18, 100_000e18);
        w.setCapital(100_000e18);
        mr.addCollateral(address(usde), address(w));
        ftUsd.mint(address(this), 100_000e6);
        core.setDebt(1_100_000e6);
        (,,, uint256 n,,) = oracle.inputs();
        assertEq(n, (600_000e6 * uint256(99_979_000) + 400_000e6 * uint256(99_885_000) + 100_000e6 * 1e8) / 1_100_000e6);
    }

    function test_IdleCollateralAndPartialWrapperShareCounted() public {
        usdc.mint(address(mr), 10_000e6);
        usdcWrap.setShares(address(mr), 600_000e6, 1_200_000e6); // MR owns half the wrapper
        usdcWrap.setCapital(1_200_000e6);
        (,,, uint256 n,,) = oracle.inputs();
        assertEq(n, (610_000e6 * uint256(99_979_000) + 400_000e6 * uint256(99_885_000)) / 1_000_000e6);
    }

    function test_SmallNonChainlinkCollateralCountsZero() public {
        // 100k USDe (≈9.1% of held backing) behind a non-Chainlink feed, then behind none.
        FtMockToken usde = new FtMockToken("USDe", 18);
        usde.mint(address(mr), 100_000e18);
        mr.addCollateral(address(usde), address(0));
        router.setFeed(address(usde), address(new FtMockFeed(address(0xBAD), 8, 1e8)));
        (,, bool nOk, uint256 n,,) = oracle.inputs();
        assertTrue(nOk);
        assertEq(n, 99_941_400); // USDe contributes nothing
        router.setFeed(address(usde), address(0));
        (,, nOk, n,,) = oracle.inputs();
        assertTrue(nOk);
        assertEq(n, 99_941_400);
    }

    function test_StaleCollateralFeedMakesNavUnavailable() public {
        usdtUsd.set(99_885_000, block.timestamp - AGE - 1);
        assertFalse(_navOk());
        assertGt(_answer(), 0); // issuer + Curve still price it
    }

    // ── Liveness / fallbacks ──

    function test_IssuerPausedFallsBackToNavAndCurve() public {
        issuer.setReverts(true);
        (,,, uint256 n,, uint256 c) = oracle.inputs();
        assertEq(_answer(), n < c ? n : c);
    }

    function test_CurveBrokenFallsBackToIssuerAndNav() public {
        curve.setReverts(true);
        assertEq(_answer(), 99_888_000);
    }

    function test_NavBrokenStillPricedByCurve() public {
        vm.mockCallRevert(address(usdcWrap), abi.encodeWithSignature("valueOfCapital()"), "strategy");
        assertFalse(_navOk());
        assertGt(_answer(), 0);
    }

    function test_RevertsWithoutAnyBackingAwareInput() public {
        curve.setReverts(true);
        vm.mockCallRevert(address(usdcWrap), abi.encodeWithSignature("valueOfCapital()"), "strategy");
        vm.expectRevert(FtUSDPriceOracle.NoBackingAwarePrice.selector);
        oracle.latestRoundData();
    }

    function test_ZeroBackingReturnsOneWeiNotZero() public {
        usdcWrap.setCapital(0);
        usdtWrap.setCapital(0);
        issuer.setReverts(true);
        curve.setReverts(true);
        assertEq(_answer(), 1);
    }

    function test_InvalidUsdcFeedFailsClosed() public {
        usdcUsd.set(0, block.timestamp);
        vm.expectRevert();
        oracle.latestRoundData();
    }

    // ── Curve orientation ──

    function test_CurveWithUsdcAsCoin0() public {
        FtMockCurve flipped = new FtMockCurve(address(usdc), address(ftUsd), 0.95e18); // ftUSD = 0.95 USDC
        FtUSDPriceOracle.Config memory c = _config();
        c.curvePool = address(flipped);
        FtUSDPriceOracle o = new FtUSDPriceOracle(c);
        assertFalse(o.CURVE_FTUSD_IS_COIN0());
        (uint256 p,) = o.curvePrice();
        assertEq(p, uint256(0.95e18) * 99_979_000 / 1e18);
        (, int256 a,,,) = o.latestRoundData();
        assertEq(uint256(a), p);
    }

    // ── Round metadata ──

    function test_RoundMetadataUsesUsdcRoundAndOldestInput() public {
        usdcUsd.setRound(99, 99);
        usdcUsd.set(99_979_000, block.timestamp - 100);
        usdtUsd.set(99_885_000, block.timestamp - 5_000);
        (uint80 r, int256 a, uint256 s, uint256 u, uint80 ar) = oracle.latestRoundData();
        assertEq(r, 99);
        assertEq(ar, 99);
        assertEq(u, block.timestamp - 5_000);
        assertEq(s, u);
        assertGt(a, 0);
        oracle.getRoundData(99);
        vm.expectRevert(abi.encodeWithSelector(FtUSDPriceOracle.HistoricalRoundUnsupported.selector, uint80(98)));
        oracle.getRoundData(98);
    }

    function test_Metadata() public view {
        assertEq(oracle.decimals(), 8);
        assertEq(oracle.version(), 1);
        assertTrue(oracle.CURVE_FTUSD_IS_COIN0());
    }

    // ── Constructor validation ──

    function test_ConstructorRejectsBadConfig() public {
        FtUSDPriceOracle.Config memory c = _config();
        c.issuerFeed = address(0);
        vm.expectRevert(FtUSDPriceOracle.ZeroAddress.selector);
        new FtUSDPriceOracle(c);

        c = _config();
        c.maxFeedAge = 0;
        vm.expectRevert(FtUSDPriceOracle.InvalidConfig.selector);
        new FtUSDPriceOracle(c);

        c = _config();
        c.chainlinkFeedOwner = address(0xBEEF); // USDC/USD feed not owned by it
        vm.expectRevert(FtUSDPriceOracle.InvalidConfig.selector);
        new FtUSDPriceOracle(c);

        c = _config();
        c.usdc = address(usdt); // Curve pool is not ftUSD/USDT
        vm.expectRevert(FtUSDPriceOracle.InvalidConfig.selector);
        new FtUSDPriceOracle(c);

        c = _config();
        c.ftUsd = address(usdt); // core mints a different token
        vm.expectRevert(FtUSDPriceOracle.InvalidConfig.selector);
        new FtUSDPriceOracle(c);
    }

    // ── Audit fixes (Fable 5 review) ──

    // F-1: a stale-but-valid issuer feed is skipped, not propagated into round metadata.
    function test_StaleIssuerFeedIsSkipped() public {
        issuer.set(50_000_000, block.timestamp - 40 hours); // $0.50 but 40h old
        (bool iOk,, bool nOk, uint256 n, bool cOk, uint256 c) = oracle.inputs();
        assertFalse(iOk);
        assertTrue(nOk && cOk);
        (, int256 a,, uint256 u,) = oracle.latestRoundData();
        assertEq(uint256(a), n < c ? n : c);
        assertLe(block.timestamp - u, AGE);
    }

    function test_IssuerFeedAtAgeBoundStillUsed() public {
        issuer.set(90_000_000, block.timestamp - AGE);
        (, int256 a,, uint256 u,) = oracle.latestRoundData();
        assertEq(a, 90_000_000);
        assertEq(u, block.timestamp - AGE);
    }

    // F-2: no verifiable collateral feed (e.g. Chainlink owner rotation) => NAV unavailable, not zero.
    function test_AllCollateralUnverifiableMakesNavUnavailable() public {
        router.setFeed(address(usdc), address(new FtMockFeed(address(0xAE11), 8, 99_979_000)));
        router.setFeed(address(usdt), address(new FtMockFeed(address(0xAE11), 8, 99_885_000)));
        (bool iOk, uint256 i, bool nOk,, bool cOk, uint256 c) = oracle.inputs();
        assertFalse(nOk);
        assertTrue(iOk && cOk);
        assertEq(_answer(), i < c ? i : c);
        assertGt(_answer(), 0.99e8);
    }

    // NEW-1: a dominant unverifiable coin makes NAV unavailable even if another coin is verifiable.
    function test_DominantUnverifiableCollateralMakesNavUnavailable() public {
        router.setFeed(address(usdt), address(new FtMockFeed(address(0xAE11), 8, 99_885_000))); // 40%
        assertFalse(_navOk());
        (bool iOk, uint256 i,,, bool cOk, uint256 c) = oracle.inputs();
        assertTrue(iOk && cOk);
        assertEq(_answer(), i < c ? i : c);
    }

    function test_VerifiableDustCannotMaskUnverifiableBacking() public {
        router.setFeed(address(usdc), address(new FtMockFeed(address(0xAE11), 8, 99_979_000)));
        usdtWrap.setShares(address(mr), 1e6, 1e6);
        usdtWrap.setCapital(1e6); // $1 verifiable
        assertFalse(_navOk());
        assertGt(_answer(), 0.99e8);
    }

    function test_UnverifiedCoinNavDistrustBoundary() public {
        usdcUsd.set(1e8, block.timestamp);
        usdtUsd.set(1e8, block.timestamp);
        FtMockToken x = new FtMockToken("X", 6);
        mr.addCollateral(address(x), address(0));
        router.setFeed(address(x), address(new FtMockFeed(address(0xAE11), 8, 1e8)));
        x.mint(address(mr), 1e6); // a held coin without a verifiable feed

        usdtWrap.setCapital(300_000e6); // NAV exactly $0.90
        (,, bool nOk, uint256 n,,) = oracle.inputs();
        assertTrue(nOk);
        assertEq(n, 90_000_000);

        usdtWrap.setCapital(300_000e6 - 1); // just under $0.90
        assertFalse(_navOk());
    }

    function test_AllVerifiedRealLossAlwaysUsesNav() public {
        usdcWrap.setCapital(60_000e6);
        usdtWrap.setCapital(40_000e6); // 90% loss, every coin verifiable
        (,, bool nOk, uint256 n,,) = oracle.inputs();
        assertTrue(nOk);
        assertLt(n, 10_000_000);
        assertEq(_answer(), n);
    }

    function test_UnverifiedCoinWithLossFallsBackToCurveAndIssuer() public {
        router.setFeed(address(usdt), address(new FtMockFeed(address(0xAE11), 8, 99_885_000)));
        usdcWrap.setCapital(300_000e6);
        assertFalse(_navOk());
        (bool iOk, uint256 i,,, bool cOk, uint256 c) = oracle.inputs();
        assertTrue(iOk && cOk);
        assertEq(_answer(), i < c ? i : c);
    }

    // Curve liquidity floor.
    function test_CurveBelowLiquidityFloorUnavailable() public {
        curve.setBalances(60_000e6, 39_999e6); // 99,999 < 100,000
        (,,,, bool cOk,) = oracle.inputs();
        assertFalse(cOk);
        assertEq(_answer(), 99_888_000); // issuer < NAV
        curve.setBalances(60_000e6, 40_000e6); // exactly at the floor
        (,,,, cOk,) = oracle.inputs();
        assertTrue(cOk);
    }

    function test_CurveOneSidedSellOffStillCounts() public {
        curve.setBalances(400_000e6, 0); // USDC side drained in a run
        curve.setEma(2e18); // ftUSD ≈ 0.5 USDC
        (,,,, bool cOk, uint256 c) = oracle.inputs();
        assertTrue(cOk);
        assertEq(_answer(), c);
        assertLt(c, 0.51e8);
    }

    // F-3: gas-burning issuer contracts only disable the input they sit in.
    function test_GasBombIssuerFeedOnlyDisablesIssuer() public {
        vm.etch(address(issuer), address(new FtGasBomb()).code);
        (bool ok, bytes memory ret) = address(oracle).staticcall{gas: oracle.MIN_CALL_GAS() + 10_000}(
            abi.encodeWithSignature("latestRoundData()")
        );
        assertTrue(ok);
        (, int256 a,,,) = abi.decode(ret, (uint80, int256, uint256, uint256, uint80));
        (,,, uint256 n,, uint256 c) = oracle.inputs();
        assertEq(uint256(a), n < c ? n : c);
    }

    function test_GasBombsInIssuerAndNavFallBackToCurve() public {
        vm.etch(address(issuer), address(new FtGasBomb()).code);
        vm.etch(address(usdcWrap), address(new FtGasBomb()).code);
        (bool ok, bytes memory ret) = address(oracle).staticcall{gas: oracle.MIN_CALL_GAS() + 10_000}(
            abi.encodeWithSignature("latestRoundData()")
        );
        assertTrue(ok);
        (, int256 a,,,) = abi.decode(ret, (uint80, int256, uint256, uint256, uint80));
        (uint256 c,) = oracle.curvePrice();
        assertEq(uint256(a), c);
    }

    function test_ExactMinCallGasRevertsAndSmallMarginSucceeds() public view {
        (bool ok, bytes memory ret) =
            address(oracle).staticcall{gas: oracle.MIN_CALL_GAS()}(abi.encodeWithSignature("latestRoundData()"));
        assertFalse(ok);
        assertEq(bytes4(ret), FtUSDPriceOracle.InsufficientGas.selector);
        (ok,) = address(oracle).staticcall{gas: oracle.MIN_CALL_GAS() + 5_000}(
            abi.encodeWithSignature("latestRoundData()")
        );
        assertTrue(ok);
    }

    function test_GasBombsEverywhereFailClosedNotOutOfGas() public {
        vm.etch(address(issuer), address(new FtGasBomb()).code);
        vm.etch(address(usdcWrap), address(new FtGasBomb()).code);
        vm.etch(address(usdtWrap), address(new FtGasBomb()).code);
        vm.etch(address(curve), address(new FtGasBomb()).code);
        (bool ok, bytes memory ret) = address(oracle).staticcall{gas: oracle.MIN_CALL_GAS() + 10_000}(
            abi.encodeWithSignature("latestRoundData()")
        );
        assertFalse(ok);
        assertEq(bytes4(ret), FtUSDPriceOracle.NoBackingAwarePrice.selector);
    }

    function test_MaxCollateralsColdNavWithinGasCap() public {
        for (uint256 i; i < 30; ++i) {
            FtMockToken tk = new FtMockToken("X", 6);
            FtMockFeed f = new FtMockFeed(CL, 8, 1e8);
            FtMockWrapper w = new FtMockWrapper();
            w.setShares(address(mr), 1_000e6, 1_000e6);
            w.setCapital(1_000e6);
            router.setFeed(address(tk), address(f));
            mr.addCollateral(address(tk), address(w));
            vm.cool(address(tk));
            vm.cool(address(f));
            vm.cool(address(w));
        }
        vm.cool(address(mr));
        vm.cool(address(router));
        vm.cool(address(oracle));
        uint256 g = gasleft();
        oracle.navPrice();
        assertLt(g - gasleft(), oracle.NAV_GAS_LIMIT() / 2);
        assertTrue(_navOk());
    }

    function test_UnverifiableThenStaleMakesNavUnavailable() public {
        router.setFeed(address(usdc), address(new FtMockFeed(address(0xAE11), 8, 99_979_000)));
        usdtUsd.set(99_885_000, block.timestamp - AGE - 1);
        assertFalse(_navOk());
        assertGt(_answer(), 0.99e8);
    }

    function test_StaleIssuerPlusNavDownMetadataStaysFresh() public {
        issuer.set(50_000_000, block.timestamp - 40 hours);
        router.setFeed(address(usdc), address(new FtMockFeed(address(0xAE11), 8, 1e8)));
        router.setFeed(address(usdt), address(new FtMockFeed(address(0xAE11), 8, 1e8)));
        (, int256 a,, uint256 u,) = oracle.latestRoundData();
        (uint256 c,) = oracle.curvePrice();
        assertEq(uint256(a), c);
        assertEq(u, block.timestamp);
    }

    function test_RevertsBelowMinCallGas() public {
        (bool ok, bytes memory ret) =
            address(oracle).staticcall{gas: 1_000_000}(abi.encodeWithSignature("latestRoundData()"));
        assertFalse(ok);
        assertEq(bytes4(ret), FtUSDPriceOracle.InsufficientGas.selector);
    }

    // F-7: feed age must stay below settlement's 36h staleness budget.
    function test_ConstructorRejectsFeedAgeAtOrAboveSettlementStaleness() public {
        FtUSDPriceOracle.Config memory c = _config();
        c.maxFeedAge = 36 hours;
        vm.expectRevert(FtUSDPriceOracle.InvalidConfig.selector);
        new FtUSDPriceOracle(c);
        c.maxFeedAge = 36 hours - 1;
        new FtUSDPriceOracle(c);
    }

    // Auditor containment PoCs (F-5) and boundaries.
    function test_WrapperZeroSupplyWithSharesDisablesNavOnly() public {
        usdcWrap.setShares(address(mr), 1e6, 0);
        assertFalse(_navOk());
        assertGt(_answer(), 0);
    }

    function test_Decimals78CollateralDisablesNavOnly() public {
        FtMockToken weird = new FtMockToken("W", 78);
        router.setFeed(address(weird), address(new FtMockFeed(CL, 8, 1e8)));
        mr.addCollateral(address(weird), address(0));
        weird.mint(address(mr), 1);
        assertFalse(_navOk());
        assertGt(_answer(), 0);
    }

    function test_DonationCannotExceedOtherInputsOrCap() public {
        usdc.mint(address(mr), 100_000_000e6);
        (bool iOk, uint256 i,,, bool cOk, uint256 c) = oracle.inputs();
        assertTrue(iOk && cOk);
        uint256 floor = i < c ? i : c;
        assertEq(_answer(), floor < 1e8 ? floor : 1e8);
    }

    function test_CollateralFeedAtAgeBound() public {
        usdtUsd.set(99_885_000, block.timestamp - AGE);
        (, int256 a,, uint256 u,) = oracle.latestRoundData();
        assertGt(a, 0);
        assertEq(u, block.timestamp - AGE);
    }

    function test_TooManyCollateralsDisablesNavOnly() public {
        for (uint256 i; i < 31; ++i) {
            mr.addCollateral(address(new FtMockToken("X", 6)), address(0));
        }
        assertFalse(_navOk()); // 33 listed
        assertGt(_answer(), 0);
    }

    // Invariant: answer never exceeds $1 or any available input.
    function testFuzz_AnswerIsMinOfAvailableInputsAndCapped(
        uint64 issuerAns,
        uint64 usdtCapital,
        uint64 ema,
        uint32 usdcPx
    ) public {
        issuer.set(int256(bound(uint256(issuerAns), 1, 2e8)), block.timestamp);
        usdtWrap.setCapital(bound(uint256(usdtCapital), 0, 2_000_000e6));
        curve.setEma(bound(uint256(ema), 0.5e18, 2e18));
        usdcUsd.set(int256(bound(uint256(usdcPx), 0.5e8, 1.2e8)), block.timestamp);

        (bool iOk, uint256 i, bool nOk, uint256 n, bool cOk, uint256 c) = oracle.inputs();
        uint256 a = _answer();
        assertLe(a, 1e8);
        assertGt(a, 0);
        if (iOk) assertLe(a, i);
        if (nOk) assertLe(a, n == 0 ? 1 : n);
        if (cOk) assertLe(a, c);
        uint256 expected = 1e8;
        if (iOk && i < expected) expected = i;
        if (nOk && n < expected) expected = n;
        if (cOk && c < expected) expected = c;
        assertEq(a, expected == 0 ? 1 : expected);
    }

    function _navOk() internal view returns (bool nOk) {
        (,, nOk,,,) = oracle.inputs();
    }
}
