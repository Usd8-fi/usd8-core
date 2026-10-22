// SPDX-License-Identifier: MIT
pragma solidity 0.8.29;

import {Script, console2} from "forge-std/Script.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IHooks} from "@uniswap/v4-core/src/interfaces/IHooks.sol";
import {PoolKey} from "@uniswap/v4-core/src/types/PoolKey.sol";
import {PoolId} from "@uniswap/v4-core/src/types/PoolId.sol";
import {Currency} from "@uniswap/v4-core/src/types/Currency.sol";
import {StateLibrary} from "@uniswap/v4-core/src/libraries/StateLibrary.sol";
import {TickMath} from "@uniswap/v4-core/src/libraries/TickMath.sol";
import {SqrtPriceMath} from "@uniswap/v4-core/src/libraries/SqrtPriceMath.sol";
import {LiquidityAmounts} from "@uniswap/v4-periphery/src/libraries/LiquidityAmounts.sol";
import {Actions} from "@uniswap/v4-periphery/src/libraries/Actions.sol";
import {IPositionManager} from "@uniswap/v4-periphery/src/interfaces/IPositionManager.sol";
import {IPoolInitializer_v4} from "@uniswap/v4-periphery/src/interfaces/IPoolInitializer_v4.sol";
import {IAllowanceTransfer} from "permit2/src/interfaces/IAllowanceTransfer.sol";

interface IUSD8TreasuryMint {
    function mintUSD8(uint256 usdcAmount) external;
}

/// @title CreateUsd8UsdcPool
/// @notice Creates the plain (no-hook) USD8/USDC Uniswap v4 pool at exactly 1:1 and adds two
///         positions in the same transaction, so nobody can trade or re-price the pool between
///         creation and the deposit:
///         - main:     0.999 - 1.001 USDC per USD8, half USD8 / half USDC, almost all the capital
///         - backstop: 0.98  - 1.02, the same 50/50 shape but wider and small: trades that run
///                     past the main range still fill (at a worse price) instead of moving the
///                     price for gas alone.
/// @dev USD8 sorts below USDC, so currency0 = USD8 (18 dec), currency1 = USDC (6 dec).
///      Missing USD8 is minted 1:1 from the sender's USDC through the Treasury first.
///      Each position's token amounts are exact caps, computed at 1:1 with the pool's own rounding:
///      at any other price a position needs more of one token than its cap and the transaction reverts.
///
///      Env: SENDER (required). Optional: OWNER (LP NFT recipient, default SENDER),
///      MAIN_USD8 / MAIN_USDC (default 9,500 each), BACKSTOP_USD8 / BACKSTOP_USDC (default 500 each).
///      Each position takes the largest liquidity both amounts allow, so the side that binds is
///      deposited in full and the other a few dollars short of its budget.
contract CreateUsd8UsdcPool is Script {
    using StateLibrary for IPoolManager;

    IPoolManager constant POOL_MANAGER = IPoolManager(0x000000000004444c5dc75cB358380D2e3dE08A90);
    IPositionManager constant POSM = IPositionManager(0xbD216513d74C8cf14cf4747E6AaA6420FF64ee9e);
    IAllowanceTransfer constant PERMIT2 = IAllowanceTransfer(0x000000000022D473030F116dDEE9F6B43aC78BA3);
    address constant TREASURY = 0x0EaE2d44dfeb2154F60CD702Dc2C9c5aBb090F05;
    IERC20 constant USD8 = IERC20(0x2fE01f5E235eeaB9045066f873f531dE20f31947);
    IERC20 constant USDC = IERC20(0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48);

    uint24 constant FEE = 100; // 0.01%
    int24 constant TICK_SPACING = 1;
    /// @dev 1 USDC per USD8: sqrt(1e6 / 1e18) * 2^96.
    uint160 constant SQRT_PRICE_1_TO_1 = 79228162514264337593543;

    // Raw price = USDC-per-USD8 * 1e-12; tick = log_1.0001(raw price). Spacing 1, so any tick is valid.
    // 1:1 sits at tick -276324.03; both ranges are symmetric around tick -276324.
    int24 constant MAIN_TICK_LOWER = -276334; // 0.99900
    int24 constant MAIN_TICK_UPPER = -276314; // 1.00100
    int24 constant BACKSTOP_TICK_LOWER = -276526; // 0.98001
    int24 constant BACKSTOP_TICK_UPPER = -276122; // 1.02041

    struct Plan {
        PoolKey key;
        bool initialize;
        uint128 mainLiquidity;
        uint128 backstopLiquidity;
        uint256 mainUsd8; // exact amounts the pool will take, rounded up as the pool rounds
        uint256 mainUsdc;
        uint256 backstopUsd8;
        uint256 backstopUsdc;
        uint256 usd8Needed; // totals across both positions
        uint256 usdcNeeded;
        uint256 usdcToMint; // USDC converted to USD8 through the Treasury first
    }

    function poolKey() public pure returns (PoolKey memory) {
        return PoolKey({
            currency0: Currency.wrap(address(USD8)),
            currency1: Currency.wrap(address(USDC)),
            fee: FEE,
            tickSpacing: TICK_SPACING,
            hooks: IHooks(address(0))
        });
    }

    function plan(address sender, uint256 mainUsd8, uint256 mainUsdc, uint256 backstopUsd8, uint256 backstopUsdc)
        public
        view
        returns (Plan memory p)
    {
        p.key = poolKey();
        (uint160 sqrtPriceX96,,,) = POOL_MANAGER.getSlot0(p.key.toId());
        if (sqrtPriceX96 == 0) {
            p.initialize = true;
        } else {
            require(sqrtPriceX96 == SQRT_PRICE_1_TO_1, "pool exists at a price other than 1:1");
        }

        uint160 sqrtMainLower = TickMath.getSqrtPriceAtTick(MAIN_TICK_LOWER);
        uint160 sqrtMainUpper = TickMath.getSqrtPriceAtTick(MAIN_TICK_UPPER);
        uint160 sqrtBackLower = TickMath.getSqrtPriceAtTick(BACKSTOP_TICK_LOWER);
        uint160 sqrtBackUpper = TickMath.getSqrtPriceAtTick(BACKSTOP_TICK_UPPER);

        p.mainLiquidity = LiquidityAmounts.getLiquidityForAmounts(
            SQRT_PRICE_1_TO_1, sqrtMainLower, sqrtMainUpper, mainUsd8, mainUsdc
        );
        p.backstopLiquidity = LiquidityAmounts.getLiquidityForAmounts(
            SQRT_PRICE_1_TO_1, sqrtBackLower, sqrtBackUpper, backstopUsd8, backstopUsdc
        );

        // Price is inside both ranges: USD8 covers [price, upper], USDC covers [lower, price].
        p.mainUsd8 = SqrtPriceMath.getAmount0Delta(SQRT_PRICE_1_TO_1, sqrtMainUpper, p.mainLiquidity, true);
        p.mainUsdc = SqrtPriceMath.getAmount1Delta(sqrtMainLower, SQRT_PRICE_1_TO_1, p.mainLiquidity, true);
        p.backstopUsd8 = SqrtPriceMath.getAmount0Delta(SQRT_PRICE_1_TO_1, sqrtBackUpper, p.backstopLiquidity, true);
        p.backstopUsdc = SqrtPriceMath.getAmount1Delta(sqrtBackLower, SQRT_PRICE_1_TO_1, p.backstopLiquidity, true);
        p.usd8Needed = p.mainUsd8 + p.backstopUsd8;
        p.usdcNeeded = p.mainUsdc + p.backstopUsdc;

        uint256 usd8Have = USD8.balanceOf(sender);
        if (usd8Have < p.usd8Needed) {
            p.usdcToMint = (p.usd8Needed - usd8Have + 1e12 - 1) / 1e12; // round up to whole USDC wei
        }
        require(USDC.balanceOf(sender) >= p.usdcNeeded + p.usdcToMint, "sender lacks USDC");
    }

    function run() external {
        address sender = vm.envAddress("SENDER");
        address owner = vm.envOr("OWNER", sender);
        Plan memory p = plan(
            sender,
            vm.envOr("MAIN_USD8", uint256(9_500e18)),
            vm.envOr("MAIN_USDC", uint256(9_500e6)),
            vm.envOr("BACKSTOP_USD8", uint256(500e18)),
            vm.envOr("BACKSTOP_USDC", uint256(500e6))
        );
        _log(p, owner);

        vm.startBroadcast(sender);
        if (p.usdcToMint != 0) {
            USDC.approve(TREASURY, p.usdcToMint);
            IUSD8TreasuryMint(TREASURY).mintUSD8(p.usdcToMint);
        }
        // Exact allowances only; expiry is a bound on the Permit2 allowance, not on the swap.
        USDC.approve(address(PERMIT2), p.usdcNeeded);
        USD8.approve(address(PERMIT2), p.usd8Needed);
        uint48 expiry = uint48(block.timestamp + 7 days);
        PERMIT2.approve(address(USDC), address(POSM), uint160(p.usdcNeeded), expiry);
        PERMIT2.approve(address(USD8), address(POSM), uint160(p.usd8Needed), expiry);
        POSM.multicall(_calls(p, owner));
        vm.stopBroadcast();
    }

    function _calls(Plan memory p, address owner) internal view returns (bytes[] memory calls) {
        bytes memory actions =
            abi.encodePacked(uint8(Actions.MINT_POSITION), uint8(Actions.MINT_POSITION), uint8(Actions.SETTLE_PAIR));
        bytes[] memory params = new bytes[](3);
        params[0] = abi.encode(
            p.key, MAIN_TICK_LOWER, MAIN_TICK_UPPER, p.mainLiquidity, p.mainUsd8, p.mainUsdc, owner, bytes("")
        );
        params[1] = abi.encode(
            p.key,
            BACKSTOP_TICK_LOWER,
            BACKSTOP_TICK_UPPER,
            p.backstopLiquidity,
            p.backstopUsd8,
            p.backstopUsdc,
            owner,
            bytes("")
        );
        params[2] = abi.encode(p.key.currency0, p.key.currency1);
        bytes memory modify =
            abi.encodeCall(IPositionManager.modifyLiquidities, (abi.encode(actions, params), block.timestamp + 7 days));

        if (p.initialize) {
            calls = new bytes[](2);
            calls[0] = abi.encodeCall(IPoolInitializer_v4.initializePool, (p.key, SQRT_PRICE_1_TO_1));
            calls[1] = modify;
        } else {
            calls = new bytes[](1);
            calls[0] = modify;
        }
    }

    function _log(Plan memory p, address owner) internal pure {
        console2.log("pool id");
        console2.logBytes32(PoolId.unwrap(p.key.toId()));
        console2.log("initialize pool", p.initialize);
        console2.log("USD8 into pool (wei)", p.usd8Needed);
        console2.log("USDC into pool (6 dec)", p.usdcNeeded);
        console2.log("USDC minted to USD8 first (6 dec)", p.usdcToMint);
        console2.log("LP NFT owner", owner);
    }
}
