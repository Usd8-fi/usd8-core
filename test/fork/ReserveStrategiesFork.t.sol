// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IMorpho, Id, Market, MarketParams} from "vault-v2/lib/morpho-blue/src/interfaces/IMorpho.sol";
import {MarketParamsLib} from "vault-v2/lib/morpho-blue/src/libraries/MarketParamsLib.sol";
import {AaveV3USDCStrategy} from "../../src/strategies/AaveV3USDCStrategy.sol";
import {MorphoMarketStrategy} from "../../src/strategies/MorphoMarketStrategy.sol";
import {MorphoPTReUSDDec2026Strategy} from "../../src/strategies/MorphoPTReUSDDec2026Strategy.sol";
import {StrategyBase} from "../../src/strategies/StrategyBase.sol";
import {IStrategy} from "../../src/interfaces/IStrategy.sol";
import {Registry} from "../../src/Registry.sol";

interface ITreasuryFork {
    function addStrategy(address s, uint256 index) external;
    function removeStrategy(address s) external;
    function depositToStrategy(address s, uint256 amount) external;
    function withdrawFromStrategy(address s, uint256 amount) external;
    function mintUSD8(uint256 usdcAmount) external;
    function redeemUSD8(uint256 usd8Amount, uint256 minUsdcOut) external;
    function getReserveBalance() external view returns (uint256);
    function registry() external view returns (address);
}

/// @dev Same base with caller-chosen parameters, to exercise constructor checks.
contract MorphoMarketStrategyHarness is MorphoMarketStrategy {
    constructor(address treasury_, Registry registry_, IMorpho morpho_, MarketParams memory params_, Id expectedId_)
        MorphoMarketStrategy(treasury_, registry_, morpho_, params_, expectedId_)
    {}
}

/// @notice Runs both reserve strategies through the live Ethereum Treasury, Aave V3
///         Core and the Morpho USDC / PT-reUSD-10DEC2026 market. Skipped unless
///         MAINNET_RPC_URL is set.
contract ReserveStrategiesForkTest is Test {
    using MarketParamsLib for MarketParams;

    address constant TREASURY = 0x0EaE2d44dfeb2154F60CD702Dc2C9c5aBb090F05;
    address constant ADMIN = 0xB2E999D531D45a9115dA7706adFc651999f3c1F1; // admin and timelock during beta
    IERC20 constant USDC = IERC20(0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48);
    IERC20 constant A_USDC = IERC20(0x98C23E9d8f34FEFb1B7BD6a91B7FF122F4e16F5c);
    IMorpho constant MORPHO = IMorpho(0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb);
    address constant PT = 0xeCfaFdC7741323a945A163ed068B5a3C43483957;
    address constant USER = address(0xA11CE);
    address constant BORROWER = address(0xB0B);
    address constant STRANGER = address(0xBAD);

    ITreasuryFork treasury = ITreasuryFork(TREASURY);
    Registry registry;
    AaveV3USDCStrategy aave;
    MorphoPTReUSDDec2026Strategy morpho;
    bool noFork;

    function setUp() public {
        string memory rpc = vm.envOr("MAINNET_RPC_URL", string(""));
        if (bytes(rpc).length == 0) {
            noFork = true;
            return;
        }
        vm.createSelectFork(rpc);
        registry = Registry(treasury.registry());
        aave = new AaveV3USDCStrategy(TREASURY, registry);
        morpho = new MorphoPTReUSDDec2026Strategy(TREASURY, registry);
        // Intended withdrawal order: Aave first, then the PT market.
        vm.startPrank(ADMIN);
        treasury.addStrategy(address(aave), 0);
        treasury.addStrategy(address(morpho), 1);
        vm.stopPrank();
    }

    // ─────────────────────────── helpers ───────────────────────────

    function _mint(uint256 usdc) internal {
        deal(address(USDC), USER, usdc);
        vm.startPrank(USER);
        USDC.approve(TREASURY, usdc);
        treasury.mintUSD8(usdc);
        vm.stopPrank();
    }

    function _deposit(address s, uint256 amount) internal {
        vm.prank(ADMIN);
        treasury.depositToStrategy(s, amount);
    }

    function _liquidity() internal view returns (uint256) {
        Market memory m = MORPHO.market(morpho.MARKET_ID());
        return m.totalSupplyAssets - m.totalBorrowAssets;
    }

    /// @dev Borrows from the PT market until only `leave` USDC is withdrawable.
    function _drainMorphoTo(uint256 leave) internal {
        MarketParams memory params = morpho.marketParams();
        MORPHO.accrueInterest(params);
        uint256 borrowAmount = _liquidity() - leave;
        uint256 collateral = 1_000_000_000e18; // far more than needed at 91.5% LLTV
        deal(PT, BORROWER, collateral);
        vm.startPrank(BORROWER);
        IERC20(PT).approve(address(MORPHO), collateral);
        MORPHO.supplyCollateral(params, collateral, BORROWER, "");
        MORPHO.borrow(params, borrowAmount, 0, BORROWER, BORROWER);
        vm.stopPrank();
        assertEq(_liquidity(), leave, "market drained to target");
    }

    // ─────────────────────────── configuration ───────────────────────────

    function test_Fork_StrategiesBindToLiveMarkets() public {
        vm.skip(noFork);
        assertEq(address(aave.A_USDC()), address(A_USDC));
        assertEq(aave.underlying(), address(USDC));
        assertEq(morpho.underlying(), address(USDC));

        MarketParams memory live = MORPHO.idToMarketParams(morpho.MARKET_ID());
        MarketParams memory pinned = morpho.marketParams();
        assertEq(Id.unwrap(pinned.id()), Id.unwrap(morpho.EXPECTED_MARKET_ID()));
        assertEq(live.loanToken, pinned.loanToken);
        assertEq(live.collateralToken, pinned.collateralToken);
        assertEq(live.oracle, pinned.oracle);
        assertEq(live.irm, pinned.irm);
        assertEq(live.lltv, pinned.lltv);
    }

    function test_Fork_MorphoConstructorRejectsWrongMarkets() public {
        vm.skip(noFork);
        MarketParams memory params = morpho.marketParams();

        // Parameters that do not hash to the reviewed id.
        Id wrongId = Id.wrap(bytes32(uint256(1)));
        vm.expectRevert(abi.encodeWithSelector(MorphoMarketStrategy.MarketIdMismatch.selector, wrongId, params.id()));
        new MorphoMarketStrategyHarness(TREASURY, registry, MORPHO, params, wrongId);

        // A market that does not lend USDC.
        MarketParams memory wethLoan = morpho.marketParams(); // fresh copy: memory structs alias
        wethLoan.loanToken = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
        vm.expectRevert(
            abi.encodeWithSelector(MorphoMarketStrategy.LoanTokenMismatch.selector, address(USDC), wethLoan.loanToken)
        );
        new MorphoMarketStrategyHarness(TREASURY, registry, MORPHO, wethLoan, wethLoan.id());

        // A USDC market that was never created.
        MarketParams memory uncreated = morpho.marketParams();
        uncreated.lltv = 0.9e18;
        vm.expectRevert(abi.encodeWithSelector(MorphoMarketStrategy.MarketNotCreated.selector, uncreated.id()));
        new MorphoMarketStrategyHarness(TREASURY, registry, MORPHO, uncreated, uncreated.id());
    }

    function test_Fork_OnlyTreasuryMovesPrincipal() public {
        vm.skip(noFork);
        vm.startPrank(STRANGER);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.UnauthorizedTreasury.selector, STRANGER));
        aave.deploy(1);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.UnauthorizedTreasury.selector, STRANGER));
        aave.withdraw(1);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.UnauthorizedTreasury.selector, STRANGER));
        morpho.deploy(1);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.UnauthorizedTreasury.selector, STRANGER));
        morpho.withdraw(1);
        vm.stopPrank();
    }

    function test_Fork_PositionAndUsdcCannotBeSwept() public {
        vm.skip(noFork);
        _mint(1_000e6);
        _deposit(address(aave), 500e6);
        _deposit(address(morpho), 500e6);
        vm.startPrank(ADMIN);
        vm.expectRevert();
        aave.sweepToken(A_USDC, ADMIN);
        vm.expectRevert();
        aave.sweepToken(USDC, ADMIN);
        vm.expectRevert();
        morpho.sweepToken(USDC, ADMIN);
        vm.stopPrank();
    }

    // ─────────────────────────── lifecycle ───────────────────────────

    function _lifecycle(address s, uint256 amount) internal {
        _mint(amount);
        uint256 reserveBefore = treasury.getReserveBalance();
        _deposit(s, amount);
        uint256 value = IStrategy(s).totalAssets();
        assertApproxEqAbs(value, amount, 2, "deployed value");
        assertApproxEqAbs(treasury.getReserveBalance(), reserveBefore, 2, "reserve preserved on deploy");

        vm.warp(block.timestamp + 30 days);
        uint256 grown = IStrategy(s).totalAssets();
        assertGt(grown, value, "interest accrues");

        uint256 idleBefore = USDC.balanceOf(TREASURY);
        vm.prank(ADMIN);
        treasury.withdrawFromStrategy(s, type(uint256).max);
        assertEq(IStrategy(s).totalAssets(), 0, "fully exited, no dust");
        assertApproxEqAbs(USDC.balanceOf(TREASURY) - idleBefore, grown, 1, "Treasury received principal + interest");
    }

    function test_Fork_Aave_DeployAccrueWithdrawAll() public {
        vm.skip(noFork);
        _lifecycle(address(aave), 1_000_000e6);
        assertEq(A_USDC.balanceOf(address(aave)), 0, "no aToken dust");
    }

    function test_Fork_Morpho_DeployAccrueWithdrawAll() public {
        vm.skip(noFork);
        _lifecycle(address(morpho), 1_000_000e6);
        assertEq(MORPHO.position(morpho.MARKET_ID(), address(morpho)).supplyShares, 0, "no share dust");
    }

    function test_Fork_ViewValueMatchesAccruedState() public {
        vm.skip(noFork);
        _mint(1_000_000e6);
        _deposit(address(morpho), 1_000_000e6);
        vm.warp(block.timestamp + 45 days);
        uint256 viewed = morpho.totalAssets();
        MORPHO.accrueInterest(morpho.marketParams());
        assertEq(morpho.totalAssets(), viewed, "expected value equals accrued value");
    }

    function test_Fork_PartialWithdrawals() public {
        vm.skip(noFork);
        _mint(2_000_000e6);
        _deposit(address(aave), 1_000_000e6);
        _deposit(address(morpho), 1_000_000e6);

        uint256 idle = USDC.balanceOf(TREASURY);
        vm.startPrank(ADMIN);
        treasury.withdrawFromStrategy(address(aave), 250_000e6);
        treasury.withdrawFromStrategy(address(morpho), 250_000e6);
        vm.stopPrank();
        assertEq(USDC.balanceOf(TREASURY) - idle, 500_000e6, "exact partial amounts");
        assertApproxEqAbs(aave.totalAssets(), 750_000e6, 2);
        assertApproxEqAbs(morpho.totalAssets(), 750_000e6, 2);
    }

    // ─────────────────────────── illiquid market ───────────────────────────

    function test_Fork_Morpho_PaysAvailableLiquidityWhenShort() public {
        vm.skip(noFork);
        _mint(1_000_000e6);
        _deposit(address(morpho), 1_000_000e6);
        _drainMorphoTo(400_000e6);

        uint256 idle = USDC.balanceOf(TREASURY);
        vm.prank(ADMIN);
        treasury.withdrawFromStrategy(address(morpho), 1_000_000e6);
        assertEq(USDC.balanceOf(TREASURY) - idle, 400_000e6, "paid exactly the free liquidity");
        assertApproxEqAbs(morpho.totalAssets(), 600_000e6, 2, "rest stays lent");
        assertEq(_liquidity(), 0);
    }

    function test_Fork_Morpho_RevertsWhenNothingIsWithdrawable() public {
        vm.skip(noFork);
        _mint(1_000_000e6);
        _deposit(address(morpho), 1_000_000e6);
        _drainMorphoTo(0);
        vm.prank(ADMIN);
        vm.expectRevert(MorphoMarketStrategy.NoWithdrawableLiquidity.selector);
        treasury.withdrawFromStrategy(address(morpho), 1);
    }

    /// @dev A redemption larger than the Aave slice drains Aave, then takes what
    ///      the PT market can release; beyond that it fails cleanly.
    function test_Fork_RedemptionDrawsAaveThenAvailableMorphoLiquidity() public {
        vm.skip(noFork);
        _mint(1_000_000e6);
        _deposit(address(aave), 300_000e6);
        _deposit(address(morpho), 700_000e6);
        _drainMorphoTo(200_000e6);
        uint256 idle = USDC.balanceOf(TREASURY);

        // Needs more than idle + Aave + free PT liquidity: reverts, nothing moves.
        uint256 tooMuch = idle + 300_000e6 + 200_000e6 + 10e6;
        vm.prank(USER);
        vm.expectRevert();
        treasury.redeemUSD8(tooMuch * 1e12, 0);

        // Fits within idle + Aave + free PT liquidity: Aave empties, PT market pays the rest.
        uint256 fits = idle + 300_000e6 + 150_000e6;
        vm.prank(USER);
        treasury.redeemUSD8(fits * 1e12, 0);
        assertApproxEqAbs(USDC.balanceOf(USER), fits, 2, "user paid in full");
        assertLt(aave.totalAssets(), 3, "Aave drawn first");
        assertApproxEqAbs(morpho.totalAssets(), 550_000e6, 3, "PT market paid the remainder");
    }

    /// @dev With the PT market first in the queue but fully borrowed, its withdrawal
    ///      reverts and Treasury skips it; Aave serves the redemption.
    function test_Fork_RedemptionSkipsIlliquidMorpho() public {
        vm.skip(noFork);
        vm.startPrank(ADMIN);
        treasury.removeStrategy(address(morpho));
        treasury.addStrategy(address(morpho), 0);
        vm.stopPrank();

        _mint(1_000_000e6);
        _deposit(address(morpho), 500_000e6);
        _deposit(address(aave), 500_000e6);
        _drainMorphoTo(0);

        uint256 redeem = USDC.balanceOf(TREASURY) + 400_000e6;
        vm.prank(USER);
        treasury.redeemUSD8(redeem * 1e12, 0);
        assertApproxEqAbs(USDC.balanceOf(USER), redeem, 2, "user paid by Aave");
        assertApproxEqAbs(morpho.totalAssets(), 500_000e6, 2, "illiquid market untouched");
        assertApproxEqAbs(aave.totalAssets(), 100_000e6, 3, "Aave paid");
    }

    // ─────────────────────────── emergency migration ───────────────────────────

    address constant RESCUE = address(0x5AFE);

    function _approve(address s, uint256 index) internal {
        vm.prank(ADMIN); // the timelock during beta
        treasury.addStrategy(s, index);
    }

    function test_Fork_Aave_MigratesOnlyToAnApprovedStrategyAndKeepsTheReserve() public {
        vm.skip(noFork);
        _mint(1_000_000e6);
        _deposit(address(aave), 1_000_000e6);
        AaveV3USDCStrategy replacement = new AaveV3USDCStrategy(TREASURY, registry);

        vm.prank(STRANGER);
        vm.expectRevert(abi.encodeWithSelector(Registry.UnauthorizedTimelock.selector, STRANGER));
        aave.migratePosition(address(replacement));

        // A destination outside Treasury's queue would drop the funds from the reserve.
        vm.prank(ADMIN);
        vm.expectRevert(
            abi.encodeWithSelector(StrategyBase.DestinationNotApprovedStrategy.selector, address(replacement))
        );
        aave.migratePosition(address(replacement));
        vm.prank(ADMIN);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.DestinationNotApprovedStrategy.selector, RESCUE));
        aave.migratePosition(RESCUE);

        _approve(address(replacement), 2);
        uint256 reserveBefore = treasury.getReserveBalance();
        uint256 value = aave.totalAssets();
        vm.prank(ADMIN);
        aave.migratePosition(address(replacement));

        assertLe(aave.totalAssets(), 1, "old strategy emptied");
        assertApproxEqAbs(replacement.totalAssets(), value, 1, "replacement holds the position");
        assertApproxEqAbs(treasury.getReserveBalance(), reserveBefore, 2, "reserve unchanged by the migration");

        // The replacement is a normal strategy: Treasury withdraws from it as usual.
        uint256 idle = USDC.balanceOf(TREASURY);
        vm.prank(ADMIN);
        treasury.withdrawFromStrategy(address(replacement), type(uint256).max);
        assertApproxEqAbs(USDC.balanceOf(TREASURY) - idle, value, 2, "USDC back in Treasury");
    }

    function test_Fork_Morpho_AuthorizesOnlyAnApprovedStrategyAndKeepsTheReserve() public {
        vm.skip(noFork);
        _mint(1_000_000e6);
        _deposit(address(morpho), 1_000_000e6);
        MorphoAdopterStrategy adopter = new MorphoAdopterStrategy(MORPHO, USDC, TREASURY);

        // Without authorization, nobody else can withdraw the strategy's supply.
        vm.expectRevert(bytes("unauthorized"));
        adopter.adopt(morpho);

        vm.prank(STRANGER);
        vm.expectRevert(abi.encodeWithSelector(Registry.UnauthorizedTimelock.selector, STRANGER));
        morpho.setMigrator(address(adopter), true);

        vm.prank(ADMIN);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.DestinationNotApprovedStrategy.selector, address(adopter)));
        morpho.setMigrator(address(adopter), true);

        _approve(address(adopter), 2);
        vm.expectEmit(address(morpho));
        emit MorphoMarketStrategy.MigratorSet(address(adopter), true);
        vm.prank(ADMIN);
        morpho.setMigrator(address(adopter), true);
        assertTrue(MORPHO.isAuthorized(address(morpho), address(adopter)));

        uint256 reserveBefore = treasury.getReserveBalance();
        adopter.adopt(morpho);
        assertEq(morpho.totalAssets(), 0, "old strategy emptied");
        assertApproxEqAbs(adopter.totalAssets(), 1_000_000e6, 2, "adopter holds the funds");
        assertApproxEqAbs(treasury.getReserveBalance(), reserveBefore, 2, "reserve unchanged by the migration");

        // Revoking works for any address, even one no longer approved.
        vm.prank(ADMIN);
        morpho.setMigrator(address(adopter), false);
        assertFalse(MORPHO.isAuthorized(address(morpho), address(adopter)));
    }

    function test_Fork_MigrationRejectsBadRecipients() public {
        vm.skip(noFork);
        vm.startPrank(ADMIN);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.InvalidMigrationRecipient.selector, address(0)));
        morpho.setMigrator(address(0), true);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.InvalidMigrationRecipient.selector, address(morpho)));
        morpho.setMigrator(address(morpho), true);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.InvalidMigrationRecipient.selector, address(0)));
        morpho.setMigrator(address(0), false);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.InvalidMigrationRecipient.selector, address(aave)));
        aave.migratePosition(address(aave));
        // Approved destination, but nothing to move.
        vm.expectRevert(StrategyBase.NothingToMigrate.selector);
        aave.migratePosition(address(morpho));
        vm.stopPrank();
    }
}

/// @dev Test-only replacement for a Morpho market strategy: once authorized by the
///      old strategy, it withdraws that strategy's whole supply into itself and
///      reports the USDC it holds, so the funds keep counting toward the reserve.
contract MorphoAdopterStrategy is IStrategy {
    IMorpho immutable morpho;
    IERC20 immutable usdc;
    address immutable treasuryAddress;

    constructor(IMorpho morpho_, IERC20 usdc_, address treasury_) {
        morpho = morpho_;
        usdc = usdc_;
        treasuryAddress = treasury_;
    }

    function adopt(MorphoMarketStrategy from) external {
        uint256 shares = morpho.position(from.MARKET_ID(), address(from)).supplyShares;
        morpho.withdraw(from.marketParams(), 0, shares, address(from), address(this));
    }

    function underlying() external view returns (address) {
        return address(usdc);
    }

    function deploy(uint256) external {}

    function withdraw(uint256 amount) external {
        require(msg.sender == treasuryAddress, "only treasury");
        usdc.transfer(treasuryAddress, amount);
    }

    function totalAssets() external view returns (uint256) {
        return usdc.balanceOf(address(this));
    }
}
