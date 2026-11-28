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
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {IVaultV2} from "vault-v2/src/interfaces/IVaultV2.sol";
import {IVaultV2Factory} from "vault-v2/src/interfaces/IVaultV2Factory.sol";
import {USD8} from "../USD8.sol";
import {sUSD8MorphoProfitForwarder} from "../savings/sUSD8MorphoProfitForwarder.sol";

/// @title USD8 Savings Bootstrap
/// @notice Deploys, configures, and seeds a Morpho Vault V2 USD8 savings vault once,
///         plus its Treasury profit forwarder.
/// @dev The vault has no adapters: deposits stay idle in the vault and profit is
///      forwarded into it, released by `maxRate`. The seed is USD8 pulled from the
///      owner during {run} (the owner approves this contract first), so the
///      bootstrap is never pre-funded and holds nothing afterwards. Seed shares are
///      irrecoverable only when `seedSink` is an irrecoverable address.
contract USD8SavingsBootstrap {
    using SafeERC20 for IERC20;

    struct Deployment {
        address bootstrap;
        address vault;
        address forwarder;
    }

    struct Config {
        address vaultFactory;
        USD8 usd8;
        uint256 seedUsd8;
        address seedSink;
        address governance;
        uint256 maxRate;
        bytes32 salt;
    }

    address public immutable owner;
    bool public executed;

    error NotOwner();
    error AlreadyExecuted();
    error InvalidAddress();
    error InvalidFactory();
    error InvalidSeed();
    error ConfigurationCallFailed(bytes data);

    /// @param owner_ Account allowed to call {run}. Passed explicitly (rather than taken
    ///        from msg.sender) so the bootstrap can be deployed through a CREATE3 factory,
    ///        where msg.sender during construction is the factory's proxy.
    constructor(address owner_) {
        if (owner_ == address(0)) revert InvalidAddress();
        owner = owner_;
    }

    function run(Config calldata config) external returns (Deployment memory d) {
        if (msg.sender != owner) revert NotOwner();
        if (executed) revert AlreadyExecuted();
        if (
            config.vaultFactory == address(0) || address(config.usd8) == address(0) || config.seedSink == address(0)
                || config.governance == address(0)
        ) revert InvalidAddress();
        if (config.seedUsd8 == 0) revert InvalidSeed();
        executed = true;
        d.bootstrap = address(this);

        IVaultV2Factory factory = IVaultV2Factory(config.vaultFactory);
        d.vault = factory.createVaultV2(address(this), address(config.usd8), config.salt);
        if (!factory.isVaultV2(d.vault)) revert InvalidFactory();
        IVaultV2 vault = IVaultV2(d.vault);

        vault.setName("sUSD8");
        vault.setSymbol("sUSD8");
        vault.setCurator(address(this));

        d.forwarder = address(new sUSD8MorphoProfitForwarder(vault));

        _execute(vault, abi.encodeCall(IVaultV2.setIsAllocator, (address(this), true)));
        vault.setMaxRate(config.maxRate);

        IERC20 usd8 = IERC20(address(config.usd8));
        usd8.safeTransferFrom(msg.sender, address(this), config.seedUsd8);
        usd8.forceApprove(d.vault, config.seedUsd8);
        vault.deposit(config.seedUsd8, config.seedSink);

        _execute(vault, abi.encodeCall(IVaultV2.setIsAllocator, (config.governance, true)));
        _execute(vault, abi.encodeCall(IVaultV2.setIsAllocator, (address(this), false)));
        vault.setCurator(config.governance);
        vault.setOwner(config.governance);
    }

    function _execute(IVaultV2 vault, bytes memory data) internal {
        vault.submit(data);
        (bool success,) = address(vault).call(data);
        if (!success) revert ConfigurationCallFailed(data);
    }
}
