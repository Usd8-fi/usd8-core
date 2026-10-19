// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IERC4626} from "@openzeppelin/contracts/interfaces/IERC4626.sol";
import {ERC4626Strategy} from "../../src/strategies/ERC4626Strategy.sol";
import {IMerklDistributor} from "../../src/interfaces/IMerklDistributor.sol";
import {Registry} from "../../src/Registry.sol";

interface IMerklClaim {
    function claim(
        address[] calldata users,
        address[] calldata tokens,
        uint256[] calldata amounts,
        bytes32[][] calldata proofs
    ) external;
}

interface ITreasuryStrategies {
    function addStrategy(address s, uint256 index) external;
    function depositToStrategy(address s, uint256 amount) external;
    function registry() external view returns (address);
}

/// @notice Exercises the strategy's Merkl hooks against the live Ethereum
///         Distributor and the Steakhouse USDC vault. Skipped unless
///         MAINNET_RPC_URL is set.
contract StrategyMerklForkTest is Test {
    IMerklDistributor constant MERKL = IMerklDistributor(0x3Ef3D8bA38EBe18DB133cEc108f4D14CE00Dd9Ae);
    IERC4626 constant STEAKHOUSE_USDC = IERC4626(0xBEEF01735c132Ada46AA9aA4c54623cAA92A64CB);
    address constant TREASURY = 0x0EaE2d44dfeb2154F60CD702Dc2C9c5aBb090F05;
    address constant ADMIN = 0xB2E999D531D45a9115dA7706adFc651999f3c1F1;
    address constant MORPHO = 0x58D97B57BB95320F9a05dC918Aef65434969c2B2;
    address constant CLAIMER = address(0xC1A1);
    address constant REWARDS_WALLET = address(0x5AFE);
    address constant STRANGER = address(0xBAD);

    ERC4626Strategy strategy;
    bool noFork;

    function setUp() public {
        string memory rpc = vm.envOr("MAINNET_RPC_URL", string(""));
        if (bytes(rpc).length == 0) {
            noFork = true;
            return;
        }
        vm.createSelectFork(rpc);
        Registry registry = Registry(ITreasuryStrategies(TREASURY).registry());
        strategy = new ERC4626Strategy(TREASURY, registry, STEAKHOUSE_USDC);
        vm.startPrank(ADMIN); // admin and timelock during beta
        ITreasuryStrategies(TREASURY).addStrategy(address(strategy), 0);
        ITreasuryStrategies(TREASURY).depositToStrategy(address(strategy), 10e6);
        vm.stopPrank();
    }

    function _claim(address caller) internal {
        address[] memory users = new address[](1);
        users[0] = address(strategy);
        address[] memory tokens = new address[](1);
        tokens[0] = MORPHO;
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = 1e18;
        bytes32[][] memory proofs = new bytes32[][](1);
        proofs[0] = new bytes32[](0);
        vm.prank(caller, caller);
        IMerklClaim(address(MERKL)).claim(users, tokens, amounts, proofs);
    }

    function test_Fork_MerklOperatorAndRecipientApplyOnLiveDistributor() public {
        vm.skip(noFork);
        assertGt(strategy.totalAssets(), 9_999_990, "position deployed");

        // Before setup, the claimer is rejected by Merkl's operator check.
        vm.expectRevert(bytes4(keccak256("NotWhitelisted()")));
        _claim(CLAIMER);

        vm.startPrank(ADMIN);
        strategy.setMerklOperator(MERKL, CLAIMER, true);
        strategy.setMerklOperator(MERKL, CLAIMER, true); // idempotent despite Merkl's toggle
        strategy.setMerklRecipient(MERKL, REWARDS_WALLET);
        vm.stopPrank();

        assertEq(MERKL.operators(address(strategy), CLAIMER), 1, "operator enabled on live Merkl");
        assertEq(MERKL.claimRecipient(address(strategy), address(0)), REWARDS_WALLET, "recipient set on live Merkl");

        // The operator now passes Merkl's access check and only fails the proof
        // (no real reward is owed to a fresh strategy): access works.
        vm.expectRevert(bytes4(keccak256("InvalidProof()")));
        _claim(CLAIMER);

        // A stranger is still rejected.
        vm.expectRevert(bytes4(keccak256("NotWhitelisted()")));
        _claim(STRANGER);

        // Disabling works and is idempotent too.
        vm.startPrank(ADMIN);
        strategy.setMerklOperator(MERKL, CLAIMER, false);
        strategy.setMerklOperator(MERKL, CLAIMER, false);
        vm.stopPrank();
        assertEq(MERKL.operators(address(strategy), CLAIMER), 0);
        vm.expectRevert(bytes4(keccak256("NotWhitelisted()")));
        _claim(CLAIMER);
    }

    function test_Fork_VaultSharesAndUsdcStayProtected() public {
        vm.skip(noFork);
        vm.startPrank(ADMIN);
        vm.expectRevert();
        strategy.sweepToken(IERC20(address(STEAKHOUSE_USDC)), ADMIN);
        vm.expectRevert();
        strategy.sweepToken(IERC20(0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48), ADMIN);
        vm.stopPrank();
        assertGt(strategy.totalAssets(), 9_999_990, "position untouched");
    }
}
