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
import {IProfitDistributionReceiver} from "../interfaces/IProfitDistributionReceiver.sol";

/// @title sUSD8 Morpho Profit Forwarder
/// @notice Treasury profit receiver for the sUSD8 Morpho Vault V2. Forwards
///         USD8 profit straight into the vault, where Morpho's `maxRate`
///         releases it into the share price over time.
/// @dev The vault holds deposits idle (no adapters), so the USD8 forwarded here
///      is counted at once as vault assets. Checkpointing the vault first means
///      elapsed time before the payout cannot release it instantly; a raw USD8
///      transfer to the vault skips that checkpoint. Permissionless: anyone may
///      donate through it. Holds no funds and has no admin.
/// @custom:security-contact rick@usd8.fi
contract sUSD8MorphoProfitForwarder is IProfitDistributionReceiver {
    using SafeERC20 for IERC20;

    /// @notice The sUSD8 vault that receives the profit.
    IVaultV2 public immutable vault;

    /// @notice USD8, the vault's asset.
    IERC20 public immutable asset;

    /// @param vault_ The sUSD8 Morpho Vault V2.
    constructor(IVaultV2 vault_) {
        vault = vault_;
        asset = IERC20(vault_.asset());
    }

    /// @notice Checkpoints the vault, then pulls `assets` USD8 from the caller into the vault.
    /// @param assets Amount of USD8 to forward.
    function receiveProfitDistribution(uint256 assets) external {
        vault.accrueInterest();
        asset.safeTransferFrom(msg.sender, address(vault), assets);
    }
}
