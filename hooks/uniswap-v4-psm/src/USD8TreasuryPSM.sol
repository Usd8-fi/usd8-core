// SPDX-License-Identifier: MIT
pragma solidity 0.8.29;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {ILitePSM} from "v4-hooks-public/src/aggregator-hooks/implementations/LitePSM/interfaces/ILitePSM.sol";

/// @notice The USD8 Treasury functions this adapter uses.
interface IUSD8Treasury {
    function USDC() external view returns (IERC20);
    function usd8() external view returns (IERC20);
    function mintUSD8(uint256 usdcAmount) external;
    function redeemUSD8(uint256 usd8Amount, uint256 minUsdcOut) external;
}

/// @title USD8TreasuryPSM
/// @notice Presents the USD8 Treasury through Sky's LitePSM interface, so Uniswap's unmodified
///         `LitePSMAggregator` hook can route USDC <-> USD8 swaps into Treasury mint and redeem.
/// @dev gem = USDC (6 decimals), stable = USD8 (18 decimals). No fees, no owner, no state:
///      every call moves funds in and out within the same transaction and holds nothing after.
///      - sellGem: USDC in, Treasury.mintUSD8, exactly gemAmt * 1e12 USD8 out.
///      - buyGem:  gemAmt * 1e12 USD8 in, Treasury.redeemUSD8 with minUsdcOut = gemAmt, exactly
///                 gemAmt USDC out. If the reserve is below supply the Treasury pays a pro-rata
///                 haircut, which fails the min-out check, so swaps revert instead of trading below 1:1.
///      - pocket:  the Treasury itself, so quoted redeem capacity is the Treasury's idle USDC.
///                 Redemptions larger than idle still settle by pulling from strategies, but routers
///                 are only quoted what is idle.
///      - buf:     MINT_CAPACITY, the per-swap mint size the hook will quote. Minting is not
///                 otherwise limited.
/// @custom:security-contact rick@usd8.fi
contract USD8TreasuryPSM is ILitePSM {
    using SafeERC20 for IERC20;

    /// @notice USDC to USD8 decimal scale.
    uint256 public constant to18ConversionFactor = 1e12;

    /// @notice Fee on USDC -> USD8 (WAD). Treasury mint is fee-free.
    uint256 public constant tin = 0;

    /// @notice Fee on USD8 -> USDC (WAD). Treasury redeem is fee-free.
    uint256 public constant tout = 0;

    /// @notice Largest single mint the hook will quote, in USD8 (18 decimals).
    uint256 public constant MINT_CAPACITY = 10_000_000e18;

    /// @notice The USD8 Treasury.
    IUSD8Treasury public immutable treasury;

    /// @notice USDC.
    IERC20 public immutable usdc;

    /// @notice USD8.
    IERC20 public immutable usd8;

    event SellGem(address indexed owner, uint256 value, uint256 fee);
    event BuyGem(address indexed owner, uint256 value, uint256 fee);

    /// @param treasury_ The USD8 Treasury proxy.
    constructor(IUSD8Treasury treasury_) {
        treasury = treasury_;
        usdc = treasury_.USDC();
        usd8 = treasury_.usd8();
        usdc.forceApprove(address(treasury_), type(uint256).max);
    }

    /// @inheritdoc ILitePSM
    function gem() external view returns (address) {
        return address(usdc);
    }

    /// @inheritdoc ILitePSM
    function pocket() external view returns (address) {
        return address(treasury);
    }

    /// @inheritdoc ILitePSM
    function buf() external pure returns (uint256) {
        return MINT_CAPACITY;
    }

    /// @inheritdoc ILitePSM
    function sellGem(address usr, uint256 gemAmt) external returns (uint256 usd8Amt) {
        usd8Amt = gemAmt * to18ConversionFactor;
        usdc.safeTransferFrom(msg.sender, address(this), gemAmt);
        treasury.mintUSD8(gemAmt);
        usd8.safeTransfer(usr, usd8Amt);
        emit SellGem(usr, gemAmt, 0);
    }

    /// @inheritdoc ILitePSM
    function buyGem(address usr, uint256 gemAmt) external returns (uint256 usd8Amt) {
        usd8Amt = gemAmt * to18ConversionFactor;
        usd8.safeTransferFrom(msg.sender, address(this), usd8Amt);
        treasury.redeemUSD8(usd8Amt, gemAmt);
        usdc.safeTransfer(usr, gemAmt);
        emit BuyGem(usr, gemAmt, 0);
    }
}
