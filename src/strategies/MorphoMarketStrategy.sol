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
import {IMorpho, Id, Market, MarketParams} from "vault-v2/lib/morpho-blue/src/interfaces/IMorpho.sol";
import {MarketParamsLib} from "vault-v2/lib/morpho-blue/src/libraries/MarketParamsLib.sol";
import {SharesMathLib} from "vault-v2/lib/morpho-blue/src/libraries/SharesMathLib.sol";
import {MorphoLib} from "vault-v2/lib/morpho-blue/src/libraries/periphery/MorphoLib.sol";
import {MorphoBalancesLib} from "vault-v2/lib/morpho-blue/src/libraries/periphery/MorphoBalancesLib.sol";
import {IStrategy} from "../interfaces/IStrategy.sol";
import {Registry} from "../Registry.sol";
import {StrategyBase} from "./StrategyBase.sol";

/// @title MorphoMarketStrategy
/// @notice Shared logic for a Treasury strategy that lends USDC into one fixed
///         Morpho market. Each market gets its own concrete contract that pins the
///         market parameters as reviewed constants.
/// @dev Only Treasury can deploy or withdraw principal. Value is the strategy's
///      supply shares at Morpho's expected (interest-accrued) market balances, so
///      realized bad debt lowers it. Withdrawals pay what the market can release
///      now, up to the requested amount, so a highly utilized market returns part
///      of the request instead of reverting.
/// @custom:security-contact rick@usd8.fi
abstract contract MorphoMarketStrategy is IStrategy, StrategyBase {
    using SafeERC20 for IERC20;
    using MarketParamsLib for MarketParams;
    using SharesMathLib for uint256;
    using MorphoLib for IMorpho;
    using MorphoBalancesLib for IMorpho;

    /// @notice Morpho singleton the market lives on.
    IMorpho public immutable MORPHO;

    /// @notice Id of the market this strategy lends into.
    Id public immutable MARKET_ID;

    address internal immutable COLLATERAL_TOKEN;
    address internal immutable ORACLE;
    address internal immutable IRM;
    uint256 internal immutable LLTV;

    /// @notice Thrown when the market does not lend Treasury's USDC.
    error LoanTokenMismatch(address expected, address actual);

    /// @notice Thrown when the parameters do not hash to the reviewed market id.
    error MarketIdMismatch(Id expected, Id actual);

    /// @notice Thrown when the market has not been created on Morpho.
    error MarketNotCreated(Id id);

    /// @notice Thrown when a supply mints no shares.
    error ZeroSharesMinted();

    /// @notice Thrown when the market cannot release any USDC to this strategy right now.
    error NoWithdrawableLiquidity();

    /// @notice Emitted when Treasury supplies USDC to the market.
    event Deployed(uint256 amount, uint256 shares);

    /// @notice Emitted when USDC is withdrawn from the market to Treasury.
    event Withdrawn(uint256 requested, uint256 received);

    /// @notice Emitted when the timelock grants or revokes a migrator's Morpho authorization.
    event MigratorSet(address indexed migrator, bool authorized);

    /// @param _treasury   The Treasury contract that owns this strategy.
    /// @param _registry   Shared role and pause registry.
    /// @param _morpho     Morpho singleton.
    /// @param _params     Market parameters; `loanToken` must be Treasury's USDC.
    /// @param _expectedId Reviewed id the parameters must hash to.
    constructor(address _treasury, Registry _registry, IMorpho _morpho, MarketParams memory _params, Id _expectedId)
        StrategyBase(_treasury, _registry)
    {
        if (address(_morpho) == address(0)) revert ZeroAddress();
        if (_params.loanToken != address(USDC)) revert LoanTokenMismatch(address(USDC), _params.loanToken);
        Id id = _params.id();
        if (Id.unwrap(id) != Id.unwrap(_expectedId)) revert MarketIdMismatch(_expectedId, id);
        if (_morpho.lastUpdate(id) == 0) revert MarketNotCreated(id);

        MORPHO = _morpho;
        MARKET_ID = id;
        COLLATERAL_TOKEN = _params.collateralToken;
        ORACLE = _params.oracle;
        IRM = _params.irm;
        LLTV = _params.lltv;
        // One-time unlimited approval to the fixed, trusted Morpho singleton.
        USDC.forceApprove(address(_morpho), type(uint256).max);
    }

    /// @notice Parameters of the market this strategy lends into.
    function marketParams() public view returns (MarketParams memory) {
        return MarketParams({
            loanToken: address(USDC), collateralToken: COLLATERAL_TOKEN, oracle: ORACLE, irm: IRM, lltv: LLTV
        });
    }

    /// @inheritdoc IStrategy
    function underlying() external view returns (address) {
        return address(USDC);
    }

    /// @inheritdoc IStrategy
    /// @dev Treasury pushes `amount` USDC here immediately before this call.
    ///      Morpho rounds minted shares down; Treasury's reserve check bounds that loss.
    function deploy(uint256 amount) external onlyTreasury {
        (, uint256 shares) = MORPHO.supply(marketParams(), amount, 0, address(this), "");
        if (shares == 0) revert ZeroSharesMinted();
        emit Deployed(amount, shares);
    }

    /// @inheritdoc IStrategy
    /// @dev Accrues interest, then pays `min(amount, position, market liquidity)`
    ///      straight to Treasury. When the payout covers the whole position, all
    ///      shares are burned so no share dust is left behind.
    function withdraw(uint256 amount) external onlyTreasury {
        MarketParams memory params = marketParams();
        MORPHO.accrueInterest(params);

        Market memory m = MORPHO.market(MARKET_ID);
        uint256 shares = MORPHO.supplyShares(MARKET_ID, address(this));
        uint256 position = shares.toAssetsDown(m.totalSupplyAssets, m.totalSupplyShares);
        uint256 liquidity = m.totalSupplyAssets - m.totalBorrowAssets;
        uint256 toWithdraw = amount < position ? amount : position;
        if (liquidity < toWithdraw) toWithdraw = liquidity;
        if (toWithdraw == 0) revert NoWithdrawableLiquidity();

        uint256 received;
        if (toWithdraw == position) {
            (received,) = MORPHO.withdraw(params, 0, shares, address(this), treasury);
        } else {
            (received,) = MORPHO.withdraw(params, toWithdraw, 0, address(this), treasury);
        }
        emit Withdrawn(amount, received);
    }

    /// @notice Emergency recovery: let `migrator` act for this strategy on Morpho, or
    ///         revoke it. Timelock only, and not pause-gated.
    /// @dev Morpho supply positions are not tokens and cannot be transferred. An
    ///      authorized address can call `Morpho.withdraw(..., onBehalf = this,
    ///      receiver)` to take the whole supply. Granting requires `migrator` to be an
    ///      approved Treasury strategy, so it takes the funds into a position that
    ///      still counts toward the reserve; revoking works for any address, so a
    ///      stale authorization can always be cleared. The migrator could also borrow
    ///      or withdraw collateral for this strategy, but the strategy never holds
    ///      collateral. Morpho reverts if the authorization already has the requested value.
    ///      Not checked on-chain (deliberately, it is an emergency path): the timelock
    ///      must make sure `migrator` actually takes over and counts this market's
    ///      supply (withdraws it into a position it reports in `totalAssets`); a
    ///      strategy that does not would drop the funds from the reserve.
    function setMigrator(address migrator, bool authorized) external nonReentrant {
        _requireTimelock();
        if (authorized) {
            _requireApprovedDestination(migrator);
        } else if (migrator == address(0) || migrator == address(this)) {
            revert InvalidMigrationRecipient(migrator);
        }
        MORPHO.setAuthorization(migrator, authorized);
        emit MigratorSet(migrator, authorized);
    }

    /// @inheritdoc IStrategy
    /// @dev Includes interest not yet accrued on-chain. Reverts only if the
    ///      market's IRM view reverts, which halts Treasury until the strategy is removed.
    function totalAssets() public view returns (uint256) {
        return MORPHO.expectedSupplyAssets(marketParams(), address(this));
    }

    /// @dev Morpho positions are not tokens, so no token is protected beyond USDC.
    function _isPositionToken(address) internal pure override returns (bool) {
        return false;
    }
}
