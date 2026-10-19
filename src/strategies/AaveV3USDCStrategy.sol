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
import {IStrategy} from "../interfaces/IStrategy.sol";
import {Registry} from "../Registry.sol";
import {StrategyBase} from "./StrategyBase.sol";

/// @dev The subset of the Aave V3 Pool used by {AaveV3USDCStrategy}.
interface IAaveV3Pool {
    function supply(address asset, uint256 amount, address onBehalfOf, uint16 referralCode) external;
    function withdraw(address asset, uint256 amount, address to) external returns (uint256);
    function getReserveAToken(address asset) external view returns (address);
    function getVirtualUnderlyingBalance(address asset) external view returns (uint128);
}

/// @title AaveV3USDCStrategy
/// @notice Treasury strategy that supplies USDC to the Aave V3 Ethereum Core market
///         and holds aEthUSDC directly.
/// @dev Mainnet only: the Pool and aToken are fixed constants, and the constructor
///      checks that Treasury's USDC is the Pool's aEthUSDC reserve. Only Treasury
///      can deploy or withdraw principal. Value is the aToken balance, which
///      already includes accrued interest. Withdrawals pay what Aave can release
///      now, up to the requested amount, so a short-liquidity pull returns part of
///      the request instead of reverting.
/// @custom:security-contact rick@usd8.fi
contract AaveV3USDCStrategy is IStrategy, StrategyBase {
    using SafeERC20 for IERC20;

    /// @notice Aave V3 Ethereum Core Pool.
    IAaveV3Pool public constant POOL = IAaveV3Pool(0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2);

    /// @notice aEthUSDC, the interest-bearing receipt for USDC supplied to {POOL}.
    IERC20 public constant A_USDC = IERC20(0x98C23E9d8f34FEFb1B7BD6a91B7FF122F4e16F5c);

    /// @notice Thrown when Treasury's USDC is not the Pool's aEthUSDC reserve.
    error ReserveMismatch(address expectedAToken, address actualAToken);

    /// @notice Thrown when Aave cannot release any USDC to this strategy right now.
    error NoWithdrawableLiquidity();

    /// @notice Emitted when Treasury supplies USDC to Aave.
    event Deployed(uint256 amount);

    /// @notice Emitted when USDC is withdrawn from Aave to Treasury.
    event Withdrawn(uint256 requested, uint256 received);

    /// @param _treasury The Treasury contract that owns this strategy.
    /// @param _registry Shared role and pause registry.
    constructor(address _treasury, Registry _registry) StrategyBase(_treasury, _registry) {
        address aToken = POOL.getReserveAToken(address(USDC));
        if (aToken != address(A_USDC)) revert ReserveMismatch(address(A_USDC), aToken);
        // One-time unlimited approval to the fixed, trusted Pool.
        USDC.forceApprove(address(POOL), type(uint256).max);
    }

    /// @inheritdoc IStrategy
    function underlying() external view returns (address) {
        return address(USDC);
    }

    /// @inheritdoc IStrategy
    /// @dev Treasury pushes `amount` USDC here immediately before this call. A full
    ///      supply cap or a paused/frozen reserve reverts. Treasury's reserve check
    ///      bounds Aave's index rounding.
    function deploy(uint256 amount) external onlyTreasury {
        POOL.supply(address(USDC), amount, address(this), 0);
        emit Deployed(amount);
    }

    /// @inheritdoc IStrategy
    /// @dev Pays `min(amount, position, Aave's available USDC)` straight to Treasury.
    ///      Available USDC is the reserve's virtual balance, which is what Aave
    ///      lets suppliers withdraw. When the payout covers the whole position, the
    ///      strategy exits fully so no aToken dust is left behind.
    function withdraw(uint256 amount) external onlyTreasury {
        uint256 position = A_USDC.balanceOf(address(this));
        uint256 liquidity = POOL.getVirtualUnderlyingBalance(address(USDC));
        uint256 toWithdraw = amount < position ? amount : position;
        if (liquidity < toWithdraw) toWithdraw = liquidity;
        if (toWithdraw == 0) revert NoWithdrawableLiquidity();

        uint256 received =
            POOL.withdraw(address(USDC), toWithdraw == position ? type(uint256).max : toWithdraw, treasury);
        emit Withdrawn(amount, received);
    }

    /// @notice Emergency recovery: transfer the whole aEthUSDC position to `to`, an
    ///         approved Treasury strategy that counts aEthUSDC (e.g. a fixed
    ///         AaveV3USDCStrategy). Timelock only; add `to` with `addStrategy` first.
    ///         Not checked on-chain (deliberately, it is an emergency path): the timelock
    ///         must make sure `to` values the token it receives. Migrating into a strategy
    ///         that does not count it (e.g. an Aave position into a Morpho market
    ///         strategy) drops the funds from the reserve.
    function migratePosition(address to) external nonReentrant {
        _migratePositionToken(A_USDC, to);
    }

    /// @inheritdoc IStrategy
    /// @dev aEthUSDC balance is principal plus interest at the current index.
    function totalAssets() public view returns (uint256) {
        return A_USDC.balanceOf(address(this));
    }

    /// @dev aEthUSDC is the position; it can only leave via {withdraw}.
    function _isPositionToken(address token) internal pure override returns (bool) {
        return token == address(A_USDC);
    }
}
