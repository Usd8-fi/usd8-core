// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

/// @title IMerklDistributor
/// @notice The subset of Merkl's Distributor used by Treasury strategies.
/// @dev Matches the live Ethereum Distributor (proxy
///      0x3Ef3D8bA38EBe18DB133cEc108f4D14CE00Dd9Ae). Only the reward owner (here the
///      strategy) may toggle its own operators or set its claim recipient. When an
///      operator claims for the owner, Merkl ignores any recipient passed in the call
///      and pays the owner's configured recipient.
interface IMerklDistributor {
    /// @notice Flips whether `operator` may claim on behalf of `user`.
    function toggleOperator(address user, address operator) external;

    /// @notice Sets the caller's default reward recipient; `token == address(0)` applies to every token.
    function setClaimRecipient(address recipient, address token) external;

    /// @notice 1 when `operator` may claim for `user`, otherwise 0.
    function operators(address user, address operator) external view returns (uint256);

    /// @notice The recipient `user` configured for `token` (`address(0)` key = all tokens).
    function claimRecipient(address user, address token) external view returns (address);
}
