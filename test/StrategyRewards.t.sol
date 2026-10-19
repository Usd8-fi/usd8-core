// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {ERC20} from "@openzeppelin/contracts/token/ERC20/ERC20.sol";
import {ERC4626} from "@openzeppelin/contracts/token/ERC20/extensions/ERC4626.sol";
import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {ERC4626Strategy} from "../src/strategies/ERC4626Strategy.sol";
import {StrategyBase} from "../src/strategies/StrategyBase.sol";
import {IMerklDistributor} from "../src/interfaces/IMerklDistributor.sol";
import {SharedBase} from "../src/SharedBase.sol";
import {Registry} from "../src/Registry.sol";
import {MockERC20} from "./mocks/MockERC20.sol";

contract PlainVault is ERC20, ERC4626 {
    constructor(IERC20 asset_) ERC20("Plain Vault", "PV") ERC4626(asset_) {}

    function decimals() public view override(ERC20, ERC4626) returns (uint8) {
        return super.decimals();
    }
}

contract ReserveAssetStub {
    IERC20 public immutable USDC;

    constructor(IERC20 usdc_) {
        USDC = usdc_;
    }
}

/// @dev Mirrors the access and recipient rules of Merkl's live Distributor
///      (impl 0x33cc998fd4af3b6be42bac9a67fe97e9e275d2ae) without Merkle proofs.
contract MockMerklDistributor is IMerklDistributor {
    mapping(address => mapping(address => uint256)) public operators;
    mapping(address => mapping(address => address)) public claimRecipient;

    error NotTrusted();
    error NotWhitelisted();

    function toggleOperator(address user, address operator) external {
        if (user != msg.sender) revert NotTrusted();
        operators[user][operator] = 1 - operators[user][operator];
    }

    function setClaimRecipient(address recipient, address token) external {
        claimRecipient[msg.sender][token] = recipient;
    }

    /// @dev Pays `amount` of `token` owed to `user`; mirrors Merkl's recipient rule.
    function claim(address user, MockERC20 token, uint256 amount, address recipient) external {
        if (msg.sender != user && tx.origin != user && operators[user][msg.sender] == 0) revert NotWhitelisted();
        if (msg.sender != user || recipient == address(0)) {
            address set = claimRecipient[user][address(token)];
            if (set == address(0)) set = claimRecipient[user][address(0)];
            recipient = set == address(0) ? user : set;
        }
        token.mint(recipient, amount);
    }
}

/// @dev A distributor that silently ignores configuration calls.
contract IgnoringDistributor is IMerklDistributor {
    function toggleOperator(address, address) external {}
    function setClaimRecipient(address, address) external {}

    function operators(address, address) external pure returns (uint256) {
        return 0;
    }

    function claimRecipient(address, address) external pure returns (address) {
        return address(0);
    }
}

contract StrategyRewardsTest is Test {
    address constant MAINNET_USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant TREASURY = address(0xBEEF);
    address constant TIMELOCK = address(0xA11CE);
    address constant ADMIN = address(0xAD);
    address constant CLAIMER = address(0xC1A1);
    address constant REWARDS_WALLET = address(0x5AFE);
    address constant STRANGER = address(0xBAD);

    MockERC20 usdc;
    Registry registry;
    PlainVault vault;
    ERC4626Strategy strategy;
    MockMerklDistributor merkl;
    MockERC20 morpho;

    function setUp() public {
        MockERC20 template = new MockERC20("USDC", "USDC", 6);
        vm.etch(MAINNET_USDC, address(template).code);
        usdc = MockERC20(MAINNET_USDC);
        vm.etch(TREASURY, address(new ReserveAssetStub(IERC20(MAINNET_USDC))).code);
        Registry implementation = new Registry();
        registry = Registry(
            address(new ERC1967Proxy(address(implementation), abi.encodeCall(Registry.initialize, (TIMELOCK, ADMIN))))
        );
        vault = new PlainVault(IERC20(MAINNET_USDC));
        strategy = new ERC4626Strategy(TREASURY, registry, vault);
        merkl = new MockMerklDistributor();
        morpho = new MockERC20("Morpho", "MORPHO", 18);

        usdc.mint(address(strategy), 100e6);
        vm.prank(TREASURY);
        strategy.deploy(100e6);
    }

    // ── Merkl operator ──

    function test_AdminEnablesOperatorWhoCanThenClaimToConfiguredRecipient() public {
        vm.startPrank(ADMIN);
        vm.expectEmit(true, true, false, true, address(strategy));
        emit StrategyBase.MerklOperatorSet(address(merkl), CLAIMER, true);
        strategy.setMerklOperator(merkl, CLAIMER, true);
        strategy.setMerklRecipient(merkl, REWARDS_WALLET);
        vm.stopPrank();

        // The operator asks for the rewards to go to itself; Merkl ignores that.
        vm.prank(CLAIMER, CLAIMER);
        merkl.claim(address(strategy), morpho, 5e18, CLAIMER);
        assertEq(morpho.balanceOf(REWARDS_WALLET), 5e18, "rewards reach the configured recipient");
        assertEq(morpho.balanceOf(CLAIMER), 0, "operator cannot redirect");
        assertEq(morpho.balanceOf(address(strategy)), 0);
        assertEq(strategy.totalAssets(), 100e6, "position untouched");
    }

    function test_SetOperatorIsIdempotentDespiteMerklToggle() public {
        vm.startPrank(ADMIN);
        strategy.setMerklOperator(merkl, CLAIMER, true);
        strategy.setMerklOperator(merkl, CLAIMER, true); // a plain toggle would switch it off
        assertEq(merkl.operators(address(strategy), CLAIMER), 1);
        strategy.setMerklOperator(merkl, CLAIMER, false);
        strategy.setMerklOperator(merkl, CLAIMER, false);
        assertEq(merkl.operators(address(strategy), CLAIMER), 0);
        vm.stopPrank();

        vm.prank(CLAIMER, CLAIMER);
        vm.expectRevert(MockMerklDistributor.NotWhitelisted.selector);
        merkl.claim(address(strategy), morpho, 1e18, address(0));
    }

    function test_TimelockCanConfigureMerkl() public {
        vm.startPrank(TIMELOCK);
        strategy.setMerklOperator(merkl, CLAIMER, true);
        strategy.setMerklRecipient(merkl, REWARDS_WALLET);
        vm.stopPrank();
        assertEq(merkl.operators(address(strategy), CLAIMER), 1);
        assertEq(merkl.claimRecipient(address(strategy), address(0)), REWARDS_WALLET);
    }

    function test_StrangerCannotConfigureMerkl() public {
        vm.startPrank(STRANGER);
        vm.expectRevert();
        strategy.setMerklOperator(merkl, STRANGER, true);
        vm.expectRevert();
        strategy.setMerklRecipient(merkl, STRANGER);
        vm.stopPrank();
    }

    function test_OperatorRejectsZeroAddresses() public {
        vm.startPrank(ADMIN);
        vm.expectRevert(SharedBase.ZeroAddress.selector);
        strategy.setMerklOperator(IMerklDistributor(address(0)), CLAIMER, true);
        vm.expectRevert(SharedBase.ZeroAddress.selector);
        strategy.setMerklOperator(merkl, address(0), true);
        vm.stopPrank();
    }

    function test_ConfigThatDoesNotStickReverts() public {
        IgnoringDistributor ignoring = new IgnoringDistributor();
        vm.startPrank(ADMIN);
        vm.expectRevert(StrategyBase.MerklConfigNotApplied.selector);
        strategy.setMerklOperator(ignoring, CLAIMER, true);
        vm.expectRevert(StrategyBase.MerklConfigNotApplied.selector);
        strategy.setMerklRecipient(ignoring, REWARDS_WALLET);
        vm.stopPrank();
    }

    // ── Merkl recipient ──

    function test_RecipientCannotBeZeroStrategyOrTreasury() public {
        vm.startPrank(ADMIN);
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.InvalidRewardsRecipient.selector, address(0)));
        strategy.setMerklRecipient(merkl, address(0));
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.InvalidRewardsRecipient.selector, address(strategy)));
        strategy.setMerklRecipient(merkl, address(strategy));
        vm.expectRevert(abi.encodeWithSelector(StrategyBase.InvalidRewardsRecipient.selector, TREASURY));
        strategy.setMerklRecipient(merkl, TREASURY);
        vm.expectRevert(SharedBase.ZeroAddress.selector);
        strategy.setMerklRecipient(IMerklDistributor(address(0)), REWARDS_WALLET);
        vm.stopPrank();
    }

    function test_RecipientCanBeChanged() public {
        vm.startPrank(ADMIN);
        strategy.setMerklOperator(merkl, CLAIMER, true);
        strategy.setMerklRecipient(merkl, REWARDS_WALLET);
        vm.expectEmit(true, true, false, true, address(strategy));
        emit StrategyBase.MerklRecipientSet(address(merkl), address(0x5AFE2));
        strategy.setMerklRecipient(merkl, address(0x5AFE2));
        vm.stopPrank();
        vm.prank(CLAIMER, CLAIMER);
        merkl.claim(address(strategy), morpho, 2e18, address(0));
        assertEq(morpho.balanceOf(address(0x5AFE2)), 2e18);
    }

    // ── Sweep policy ──

    function test_RewardTokenOnStrategyCanBeSwept() public {
        morpho.mint(address(strategy), 7e18);
        vm.prank(ADMIN);
        strategy.sweepToken(morpho, REWARDS_WALLET);
        assertEq(morpho.balanceOf(REWARDS_WALLET), 7e18);
    }

    function test_VaultSharesCannotBeSwept() public {
        vm.prank(ADMIN);
        vm.expectRevert(abi.encodeWithSelector(SharedBase.NothingToSweep.selector, address(vault)));
        strategy.sweepToken(IERC20(address(vault)), ADMIN);
        assertEq(strategy.totalAssets(), 100e6);
    }

    function test_UsdcCannotBeSweptButGoesBackToTreasury() public {
        usdc.mint(address(strategy), 3e6); // e.g. a USDC reward that reached the strategy
        vm.startPrank(ADMIN);
        vm.expectRevert(abi.encodeWithSelector(SharedBase.NothingToSweep.selector, MAINNET_USDC));
        strategy.sweepToken(IERC20(MAINNET_USDC), ADMIN);

        vm.expectEmit(false, false, false, true, address(strategy));
        emit StrategyBase.StrayUsdcReturned(3e6);
        strategy.returnStrayUsdc();
        vm.stopPrank();
        assertEq(usdc.balanceOf(TREASURY), 3e6);
        assertEq(usdc.balanceOf(address(strategy)), 0);
        assertEq(strategy.totalAssets(), 100e6, "position untouched");
    }

    function test_ReturnStrayUsdcRequiresAdminAndBalance() public {
        vm.prank(ADMIN);
        vm.expectRevert(StrategyBase.NoStrayUsdc.selector);
        strategy.returnStrayUsdc();

        usdc.mint(address(strategy), 1e6);
        vm.prank(STRANGER);
        vm.expectRevert();
        strategy.returnStrayUsdc();
    }

    function test_StrangerCannotSweepRewards() public {
        morpho.mint(address(strategy), 1e18);
        vm.prank(STRANGER);
        vm.expectRevert();
        strategy.sweepToken(morpho, STRANGER);
    }
}
