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
import {IMerklDistributor} from "../interfaces/IMerklDistributor.sol";
import {Registry} from "../Registry.sol";
import {SharedBase} from "../SharedBase.sol";

interface ITreasuryReserveAsset {
    function USDC() external view returns (IERC20);
}

interface ITreasuryStrategyQueue {
    function strategiesLength() external view returns (uint256);
    function strategies(uint256 index) external view returns (address);
}

/// @title StrategyBase
/// @notice Shared authorization, reserve-asset discovery and reward plumbing for
///         Treasury strategies.
/// @dev Rewards never count toward {IStrategy-totalAssets}. Merkl rewards earned
///      by the strategy's position are claimed by an approved operator and paid
///      straight to a configured recipient, which converts them to USDC off-chain
///      and returns it to Treasury. Anything that still lands here (other than
///      USDC and the position itself) can be swept by an admin; stray USDC can
///      only go back to Treasury.
abstract contract StrategyBase is SharedBase {
    using SafeERC20 for IERC20;

    /// @notice Chain-specific USDC reserve asset.
    IERC20 public immutable USDC;

    /// @notice Treasury that owns this strategy.
    address public immutable treasury;

    error UnauthorizedTreasury(address caller);
    error InvalidRewardsRecipient(address recipient);
    error MerklConfigNotApplied();
    error NoStrayUsdc();
    error InvalidMigrationRecipient(address recipient);
    error DestinationNotApprovedStrategy(address destination);
    error NothingToMigrate();

    /// @notice Emitted when a Merkl operator is enabled or disabled for this strategy.
    event MerklOperatorSet(address indexed distributor, address indexed operator, bool enabled);

    /// @notice Emitted when this strategy's Merkl reward recipient changes.
    event MerklRecipientSet(address indexed distributor, address indexed recipient);

    /// @notice Emitted when stray USDC held by the strategy is returned to Treasury.
    event StrayUsdcReturned(uint256 amount);

    /// @notice Emitted when the timelock moves the strategy's whole position to `to`.
    event PositionMigrated(address indexed to, uint256 amount);

    constructor(address treasury_, Registry registry_) {
        if (treasury_ == address(0)) revert ZeroAddress();
        IERC20 usdc_ = ITreasuryReserveAsset(treasury_).USDC();
        if (address(usdc_) == address(0)) revert ZeroAddress();
        treasury = treasury_;
        USDC = usdc_;
        _setRegistry(registry_);
    }

    modifier onlyTreasury() {
        if (msg.sender != treasury) revert UnauthorizedTreasury(msg.sender);
        _;
    }

    // ─────────────────────────── Rewards (admin or timelock) ───────────────────────────

    /// @notice Allow or stop `operator` claiming this strategy's Merkl rewards.
    ///         Admin or timelock.
    /// @dev Merkl only exposes a toggle, so the current state is read first and the
    ///      call is skipped when it already matches; the result is then verified.
    ///      An operator can only trigger claims: Merkl pays this strategy's
    ///      configured recipient, never an address the operator chooses.
    function setMerklOperator(IMerklDistributor distributor, address operator, bool enabled) external nonReentrant {
        _requireAdminOrTimelock();
        if (address(distributor) == address(0) || operator == address(0)) revert ZeroAddress();
        if ((distributor.operators(address(this), operator) == 1) != enabled) {
            distributor.toggleOperator(address(this), operator);
        }
        if ((distributor.operators(address(this), operator) == 1) != enabled) revert MerklConfigNotApplied();
        emit MerklOperatorSet(address(distributor), operator, enabled);
    }

    /// @notice Route every Merkl reward token earned by this strategy to `recipient`.
    ///         Admin or timelock.
    /// @dev Sets Merkl's all-token default (`token == address(0)`). The recipient
    ///      cannot be this strategy or Treasury: rewards are not USDC and must be
    ///      converted before they can back USD8.
    function setMerklRecipient(IMerklDistributor distributor, address recipient) external nonReentrant {
        _requireAdminOrTimelock();
        if (address(distributor) == address(0)) revert ZeroAddress();
        if (recipient == address(0) || recipient == address(this) || recipient == treasury) {
            revert InvalidRewardsRecipient(recipient);
        }
        distributor.setClaimRecipient(recipient, address(0));
        if (distributor.claimRecipient(address(this), address(0)) != recipient) revert MerklConfigNotApplied();
        emit MerklRecipientSet(address(distributor), recipient);
    }

    /// @notice Send any USDC sitting in this strategy back to Treasury. Admin or timelock.
    /// @dev The strategy never holds USDC between transactions in normal operation
    ///      (deploys forward it to the vault in the same call), so a balance here is
    ///      a stray transfer or a USDC reward. It is not part of the reported value
    ///      and is excluded from {sweepToken}; returning it to Treasury is the only exit.
    function returnStrayUsdc() external nonReentrant {
        _requireAdminOrTimelock();
        uint256 amount = USDC.balanceOf(address(this));
        if (amount == 0) revert NoStrayUsdc();
        USDC.safeTransfer(treasury, amount);
        emit StrayUsdcReturned(amount);
    }

    // ─────────────────────────── Emergency position migration ───────────────────────────

    /// @dev Migration may only target another strategy already in Treasury's queue,
    ///      so migrated funds keep counting toward the reserve. The timelock adds the
    ///      destination with `Treasury.addStrategy` first (both calls in one batch once
    ///      the TimelockController governs) and can remove this strategy afterwards.
    function _requireApprovedDestination(address to) internal view {
        if (to == address(0) || to == address(this)) revert InvalidMigrationRecipient(to);
        ITreasuryStrategyQueue queue = ITreasuryStrategyQueue(treasury);
        uint256 n = queue.strategiesLength();
        for (uint256 i = 0; i < n; i++) {
            if (queue.strategies(i) == to) return;
        }
        revert DestinationNotApprovedStrategy(to);
    }

    /// @dev Moves this strategy's entire balance of the token that represents its
    ///      position to `to`, which must be an approved Treasury strategy. Only queue
    ///      membership is enforced; that `to` counts this token (e.g. a new strategy
    ///      over the same vault) is the timelock's responsibility, deliberately
    ///      unchecked on-chain because this is an emergency path. Timelock only, and
    ///      deliberately not pause-gated: it is the recovery path if
    ///      {IStrategy-withdraw} can no longer return funds.
    function _migratePositionToken(IERC20 token, address to) internal {
        _requireTimelock();
        _requireApprovedDestination(to);
        uint256 amount = token.balanceOf(address(this));
        if (amount == 0) revert NothingToMigrate();
        token.safeTransfer(to, amount);
        emit PositionMigrated(to, amount);
    }

    // ─────────────────────────── Sweep policy ───────────────────────────

    /// @dev {SharedBase-sweepToken} may recover reward and stray tokens, but never
    ///      USDC (see {returnStrayUsdc}) or the token representing the position.
    function _sweepable(address token) internal view virtual override returns (uint256) {
        if (token == address(USDC) || _isPositionToken(token)) return 0;
        return IERC20(token).balanceOf(address(this));
    }

    /// @dev True for the token(s) that represent the strategy's deployed position.
    function _isPositionToken(address token) internal view virtual returns (bool);
}
