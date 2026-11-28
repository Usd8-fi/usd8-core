// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {VaultV2Factory} from "vault-v2/src/VaultV2Factory.sol";
import {IVaultV2} from "vault-v2/src/interfaces/IVaultV2.sol";
import {Registry} from "../../src/Registry.sol";
import {USD8} from "../../src/USD8.sol";
import {Treasury} from "../../src/Treasury.sol";
import {sUSD8MorphoProfitForwarder} from "../../src/savings/sUSD8MorphoProfitForwarder.sol";
import {USD8SavingsBootstrap} from "../../src/deployment/USD8SavingsBootstrap.sol";
import {MockERC20} from "../mocks/MockERC20.sol";

contract USD8SavingsBootstrapTest is Test {
    address constant USDC_ADDR = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant GOVERNANCE = address(0xBEEF);
    address constant SEED_SINK = address(0xdead);
    uint256 constant SEED_USDC = 100e6;
    uint256 constant SEED_USD8 = 100e18;
    uint256 constant MAX_RATE = 20e16 / uint256(365 days);

    Registry registry;
    USD8 usd8;
    Treasury treasury;
    MockERC20 usdc;
    VaultV2Factory vaultFactory;

    function setUp() public {
        MockERC20 usdcTemplate = new MockERC20("USD Coin", "USDC", 6);
        vm.etch(USDC_ADDR, address(usdcTemplate).code);
        usdc = MockERC20(USDC_ADDR);

        registry = Registry(
            address(
                new ERC1967Proxy(
                    address(new Registry()), abi.encodeCall(Registry.initialize, (address(this), address(this)))
                )
            )
        );
        usd8 = USD8(address(new ERC1967Proxy(address(new USD8()), abi.encodeCall(USD8.initialize, (registry)))));
        registry.setUsd8(address(usd8));
        treasury = Treasury(
            address(
                new ERC1967Proxy(
                    address(new Treasury()), abi.encodeCall(Treasury.initialize, (registry, IERC20(USDC_ADDR)))
                )
            )
        );
        registry.setTreasury(address(treasury));
        vaultFactory = new VaultV2Factory();
    }

    function _bootstrap() internal returns (USD8SavingsBootstrap.Deployment memory d) {
        USD8SavingsBootstrap bootstrap = new USD8SavingsBootstrap(address(this));
        _mint(address(this), SEED_USDC);
        usd8.approve(address(bootstrap), SEED_USD8);
        d = bootstrap.run(
            USD8SavingsBootstrap.Config({
                vaultFactory: address(vaultFactory),
                usd8: usd8,
                seedUsd8: SEED_USD8,
                seedSink: SEED_SINK,
                governance: GOVERNANCE,
                maxRate: MAX_RATE,
                salt: keccak256("sUSD8")
            })
        );
    }

    /// forge-config: default.isolate = true
    function test_AtomicallyCreatesConfiguresAndSeedsCanonicalMorphoVault() public {
        USD8SavingsBootstrap.Deployment memory d = _bootstrap();
        IVaultV2 vault = IVaultV2(d.vault);
        sUSD8MorphoProfitForwarder forwarder = sUSD8MorphoProfitForwarder(d.forwarder);
        uint256 seedUsd8 = SEED_USD8;

        assertTrue(vaultFactory.isVaultV2(d.vault));
        assertEq(vault.asset(), address(usd8));
        assertEq(vault.name(), "sUSD8");
        assertEq(vault.symbol(), "sUSD8");
        assertEq(vault.owner(), GOVERNANCE);
        assertEq(vault.curator(), GOVERNANCE);
        assertTrue(vault.isAllocator(GOVERNANCE));
        assertFalse(vault.isAllocator(d.bootstrap));
        assertFalse(vault.isSentinel(d.bootstrap));
        assertEq(vault.adaptersLength(), 0, "no adapters: deposits stay idle");
        assertEq(vault.liquidityAdapter(), address(0));
        assertEq(vault.maxRate(), MAX_RATE);
        assertEq(vault.performanceFee(), 0);
        assertEq(vault.managementFee(), 0);
        assertEq(vault.balanceOf(SEED_SINK), seedUsd8);
        assertEq(vault.totalSupply(), seedUsd8);
        assertEq(vault.totalAssets(), seedUsd8);
        assertEq(usd8.balanceOf(d.vault), seedUsd8);
        assertEq(address(forwarder.vault()), d.vault);
        assertEq(address(forwarder.asset()), address(usd8));
        assertEq(usd8.balanceOf(d.bootstrap), 0);
        assertEq(usd8.balanceOf(address(this)), 0, "seed pulled from the owner");
        assertEq(usd8.allowance(address(this), d.bootstrap), 0, "owner approval fully used");
        assertEq(usd8.allowance(d.bootstrap, d.vault), 0);
        assertEq(vault.executableAt(abi.encodeCall(IVaultV2.setIsAllocator, (d.bootstrap, true))), 0);
        assertEq(vault.executableAt(abi.encodeCall(IVaultV2.setIsAllocator, (d.bootstrap, false))), 0);
        assertEq(vault.executableAt(abi.encodeCall(IVaultV2.setIsAllocator, (GOVERNANCE, true))), 0);
        assertEq(vault.sendAssetsGate(), address(0));
        assertEq(vault.receiveAssetsGate(), address(0));
        assertEq(vault.sendSharesGate(), address(0));
        assertEq(vault.receiveSharesGate(), address(0));
    }

    function test_RunIsOwnerOnlyAndOneShot() public {
        USD8SavingsBootstrap bootstrap = new USD8SavingsBootstrap(address(this));
        _mint(address(this), SEED_USDC);
        usd8.approve(address(bootstrap), SEED_USD8);
        USD8SavingsBootstrap.Config memory c = USD8SavingsBootstrap.Config({
            vaultFactory: address(vaultFactory),
            usd8: usd8,
            seedUsd8: SEED_USD8,
            seedSink: SEED_SINK,
            governance: GOVERNANCE,
            maxRate: MAX_RATE,
            salt: keccak256("sUSD8")
        });
        vm.prank(makeAddr("stranger"));
        vm.expectRevert(USD8SavingsBootstrap.NotOwner.selector);
        bootstrap.run(c);
        bootstrap.run(c);
        vm.expectRevert(USD8SavingsBootstrap.AlreadyExecuted.selector);
        bootstrap.run(c);
    }

    function _config() internal view returns (USD8SavingsBootstrap.Config memory) {
        return USD8SavingsBootstrap.Config({
            vaultFactory: address(vaultFactory),
            usd8: usd8,
            seedUsd8: SEED_USD8,
            seedSink: SEED_SINK,
            governance: GOVERNANCE,
            maxRate: MAX_RATE,
            salt: keccak256("sUSD8")
        });
    }

    function test_ZeroSeedReverts() public {
        USD8SavingsBootstrap bootstrap = new USD8SavingsBootstrap(address(this));
        USD8SavingsBootstrap.Config memory c = _config();
        c.seedUsd8 = 0;
        vm.expectRevert(USD8SavingsBootstrap.InvalidSeed.selector);
        bootstrap.run(c);
    }

    function test_RunWithoutOwnerApprovalRevertsAtomically() public {
        USD8SavingsBootstrap bootstrap = new USD8SavingsBootstrap(address(this));
        _mint(address(this), SEED_USDC); // owner holds USD8 but has not approved
        vm.expectRevert();
        bootstrap.run(_config());
        assertFalse(bootstrap.executed(), "nothing happened");
        assertEq(usd8.balanceOf(address(this)), SEED_USD8);
    }

    /// The minimum seed (1 wei of USD8) works end to end.
    function test_OneWeiSeedWorks() public {
        USD8SavingsBootstrap bootstrap = new USD8SavingsBootstrap(address(this));
        _mint(address(this), 1);
        usd8.approve(address(bootstrap), 1);
        USD8SavingsBootstrap.Config memory c = _config();
        c.seedUsd8 = 1;
        USD8SavingsBootstrap.Deployment memory d = bootstrap.run(c);
        assertEq(IVaultV2(d.vault).balanceOf(SEED_SINK), 1);
        assertEq(IVaultV2(d.vault).totalAssets(), 1);
    }

    function _mint(address to, uint256 usdcAmount) internal {
        usdc.mint(to, usdcAmount);
        vm.startPrank(to);
        usdc.approve(address(treasury), usdcAmount);
        treasury.mintUSD8(usdcAmount);
        vm.stopPrank();
    }

    /// forge-config: default.isolate = true
    function test_ForwarderSendsProfitToVaultReleasedByMaxRate() public {
        USD8SavingsBootstrap.Deployment memory d = _bootstrap();
        IVaultV2 vault = IVaultV2(d.vault);
        sUSD8MorphoProfitForwarder forwarder = sUSD8MorphoProfitForwarder(d.forwarder);
        address alice = makeAddr("alice");
        address payer = makeAddr("payer");

        _mint(alice, 1_000e6);
        vm.startPrank(alice);
        usd8.approve(d.vault, 1_000e18);
        uint256 shares = vault.deposit(1_000e18, alice);
        vm.stopPrank();
        assertEq(usd8.balanceOf(d.vault), 1_100e18, "deposit stays idle in the vault");

        vm.warp(block.timestamp + 30 days); // idle time must not release the later payout instantly
        uint256 ta0 = vault.totalAssets();
        _mint(payer, 50e6);
        vm.startPrank(payer);
        usd8.approve(d.forwarder, 50e18);
        forwarder.receiveProfitDistribution(50e18);
        vm.stopPrank();

        assertEq(usd8.balanceOf(d.forwarder), 0);
        assertEq(usd8.balanceOf(d.vault), 1_150e18);
        assertEq(vault.totalAssets(), ta0, "nothing released in the payout tx");

        vm.warp(block.timestamp + 1 days);
        uint256 released = vault.totalAssets() - ta0;
        assertGt(released, 0);
        assertLe(released, ta0 * 1 days * MAX_RATE / 1e18 + 1, "release capped by maxRate");

        vm.warp(block.timestamp + 365 days);
        assertEq(vault.totalAssets(), 1_150e18, "all profit released eventually");
        vm.prank(alice);
        uint256 out = vault.redeem(shares, alice, alice);
        assertApproxEqAbs(out, 1_000e18 + uint256(50e18) * 1_000 / 1_100, 1e6, "pro-rata profit");
    }

    /// forge-config: default.isolate = true
    function test_TreasuryDistributesThroughForwarder() public {
        USD8SavingsBootstrap.Deployment memory d = _bootstrap();
        address recipient = makeAddr("recipient");
        treasury.setProfitReceiver(d.forwarder, 1, Treasury.RevenueDistributionMode.ReceiveProfitDistribution);
        treasury.setProfitReceiver(recipient, 1, Treasury.RevenueDistributionMode.DirectTransfer);
        usdc.mint(address(treasury), 20e6); // surplus -> 20e18 harvest
        uint256 vaultBefore = usd8.balanceOf(d.vault);
        uint256 taBefore = IVaultV2(d.vault).totalAssets();
        treasury.harvestAndDistribute();
        uint256 toVault = usd8.balanceOf(d.vault) - vaultBefore;
        assertGt(toVault, 0);
        assertEq(toVault, usd8.balanceOf(recipient), "1:1 split");
        assertEq(usd8.balanceOf(d.forwarder), 0);
        assertEq(IVaultV2(d.vault).totalAssets(), taBefore, "not released in the distribution tx");
    }

    function test_ForwarderRevertsWithoutAllowance() public {
        USD8SavingsBootstrap.Deployment memory d = _bootstrap();
        _mint(address(this), 1e6);
        vm.expectRevert();
        sUSD8MorphoProfitForwarder(d.forwarder).receiveProfitDistribution(1e18);
    }

    /// forge-config: default.isolate = true
    function test_RegistryPauseDoesNotControlMorphoVault() public {
        USD8SavingsBootstrap.Deployment memory d = _bootstrap();
        IVaultV2 vault = IVaultV2(d.vault);
        address alice = makeAddr("alice");

        usdc.mint(alice, 10e6);
        registry.setPaused(d.vault, true);

        vm.startPrank(alice);
        usdc.approve(address(treasury), 10e6);
        treasury.mintUSD8(10e6);
        usd8.approve(d.vault, 10e18);
        uint256 shares = vault.deposit(10e18, alice);
        assertGt(vault.redeem(shares, alice, alice), 0);
        vm.stopPrank();
    }
}
