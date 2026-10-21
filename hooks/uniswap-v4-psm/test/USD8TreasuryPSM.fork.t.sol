// SPDX-License-Identifier: MIT
pragma solidity 0.8.29;

import {Test} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IHooks} from "@uniswap/v4-core/src/interfaces/IHooks.sol";
import {PoolKey} from "@uniswap/v4-core/src/types/PoolKey.sol";
import {PoolId} from "@uniswap/v4-core/src/types/PoolId.sol";
import {Currency} from "@uniswap/v4-core/src/types/Currency.sol";
import {TickMath} from "@uniswap/v4-core/src/libraries/TickMath.sol";
import {SwapParams, ModifyLiquidityParams} from "@uniswap/v4-core/src/types/PoolOperation.sol";
import {PoolSwapTest} from "@uniswap/v4-core/src/test/PoolSwapTest.sol";
import {PoolModifyLiquidityTest} from "@uniswap/v4-core/src/test/PoolModifyLiquidityTest.sol";
import {LitePSMAggregator} from "v4-hooks-public/src/aggregator-hooks/implementations/LitePSM/LitePSMAggregator.sol";
import {ILitePSM} from "v4-hooks-public/src/aggregator-hooks/implementations/LitePSM/interfaces/ILitePSM.sol";
import {USD8TreasuryPSM, IUSD8Treasury} from "../src/USD8TreasuryPSM.sol";

interface ITreasuryAdmin {
    function getReserveBalance() external view returns (uint256);
    function depositToStrategy(address strategy, uint256 amount) external;
    function registry() external view returns (address);
}

interface IUSD8TreasuryFull {
    function mintUSD8(uint256 usdcAmount) external;
}

interface IRegistry {
    function setPaused(address target, bool p) external;
}

interface IPermit2 {
    function approve(address token, address spender, uint160 amount, uint48 expiration) external;
}

interface IUniversalRouter {
    function execute(bytes calldata commands, bytes[] calldata inputs, uint256 deadline) external payable;
}

/// Universal Router v2.0 (mainnet) V4 ExactInputSingleParams layout.
struct ExactInputSingleParams {
    PoolKey poolKey;
    bool zeroForOne;
    uint128 amountIn;
    uint128 amountOutMinimum;
    bytes hookData;
}

/// Mainnet fork: real USD8 Treasury, USD8, USDC, Morpho strategy and Uniswap v4 PoolManager.
/// The hook is Uniswap's LitePSMAggregator from lib/v4-hooks-public @ 04827f7, unchanged.
contract USD8TreasuryPSMForkTest is Test {
    IPoolManager constant MANAGER = IPoolManager(0x000000000004444c5dc75cB358380D2e3dE08A90);
    address constant TREASURY = 0x0EaE2d44dfeb2154F60CD702Dc2C9c5aBb090F05;
    IERC20 constant USD8 = IERC20(0x2fE01f5E235eeaB9045066f873f531dE20f31947);
    IERC20 constant USDC = IERC20(0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48);
    address constant ADMIN = 0xB2E999D531D45a9115dA7706adFc651999f3c1F1;
    address constant MORPHO_STRATEGY = 0x4FC76e9C2DF9fb26CC7e61bfd5649AD062fB8C9f;
    IPermit2 constant PERMIT2 = IPermit2(0x000000000022D473030F116dDEE9F6B43aC78BA3);
    IUniversalRouter constant ROUTER = IUniversalRouter(0x66a9893cC07D91D95644AEDD05D03f95e1dBA8Af);

    // LitePSM ID byte (0x95) + beforeInitialize | beforeAddLiquidity | beforeSwap | beforeSwapReturnDelta.
    address constant HOOK_ADDRESS = address(uint160(0x95 << 152) | uint160(0x2888));
    uint160 constant SQRT_PRICE_1_TO_1 = 79228162514264337593543; // 2^96 * 1e-6: 1 USD8 (1e18) = 1 USDC (1e6)

    USD8TreasuryPSM psm;
    LitePSMAggregator hook;
    PoolKey key;
    PoolSwapTest swapRouter;
    PoolKey plainKey;
    address alice = makeAddr("alice");
    address lp = makeAddr("lp");

    function setUp() public {
        vm.createSelectFork(vm.envOr("FORK_RPC", string("https://ethereum-rpc.publicnode.com")));
        psm = new USD8TreasuryPSM(IUSD8Treasury(TREASURY));
        deployCodeTo(
            "LitePSMAggregator.sol:LitePSMAggregator",
            abi.encode(MANAGER, ILitePSM(address(psm)), address(USD8)),
            HOOK_ADDRESS
        );
        hook = LitePSMAggregator(payable(HOOK_ADDRESS));
        // USD8 (0x2fE0…) sorts before USDC (0xA0b8…): currency0 = USD8, currency1 = USDC.
        key = PoolKey(Currency.wrap(address(USD8)), Currency.wrap(address(USDC)), 0, 1, IHooks(HOOK_ADDRESS));
        MANAGER.initialize(key, SQRT_PRICE_1_TO_1);
        swapRouter = new PoolSwapTest(MANAGER);
        _seedPlainPool(5e19); // ~25k USD8 + ~25k USDC: also the PoolManager's USD8 float for the hook
        deal(address(USDC), alice, 1_000_000e6);
        vm.startPrank(alice);
        USDC.approve(address(swapRouter), type(uint256).max);
        USD8.approve(address(swapRouter), type(uint256).max);
        vm.stopPrank();
    }

    // ── helpers ───────────────────────────────────────────────────────────
    /// An ordinary (no-hook) USD8/USDC v4 pool. Its USD8 sits in the PoolManager, which is the
    /// balance the hook borrows from when it takes USD8 before the swapper pays it in.
    function _seedPlainPool(int256 liquidity) internal {
        plainKey = PoolKey(Currency.wrap(address(USD8)), Currency.wrap(address(USDC)), 100, 1, IHooks(address(0)));
        MANAGER.initialize(plainKey, SQRT_PRICE_1_TO_1);
        int24 tick = TickMath.getTickAtSqrtPrice(SQRT_PRICE_1_TO_1);
        PoolModifyLiquidityTest lpRouter = new PoolModifyLiquidityTest(MANAGER);
        deal(address(USDC), lp, 100_000e6);
        vm.startPrank(lp);
        USDC.approve(TREASURY, 50_000e6);
        IUSD8TreasuryFull(TREASURY).mintUSD8(50_000e6);
        USDC.approve(address(lpRouter), type(uint256).max);
        USD8.approve(address(lpRouter), type(uint256).max);
        lpRouter.modifyLiquidity(
            plainKey,
            ModifyLiquidityParams({tickLower: tick - 10, tickUpper: tick + 10, liquidityDelta: liquidity, salt: 0}),
            ""
        );
        vm.stopPrank();
    }

    function _swap(bool zeroForOne, int256 amountSpecified) internal {
        vm.prank(alice);
        swapRouter.swap(
            key,
            SwapParams({
                zeroForOne: zeroForOne,
                amountSpecified: amountSpecified,
                sqrtPriceLimitX96: zeroForOne ? TickMath.MIN_SQRT_PRICE + 1 : TickMath.MAX_SQRT_PRICE - 1
            }),
            PoolSwapTest.TestSettings({takeClaims: false, settleUsingBurn: false}),
            ""
        );
    }

    function _usdcToUsd8ExactIn(uint256 usdcIn) internal {
        _swap(false, -int256(usdcIn)); // currency1 (USDC) -> currency0 (USD8)
    }

    function _surplus() internal view returns (int256) {
        return int256(ITreasuryAdmin(TREASURY).getReserveBalance() * 1e12) - int256(USD8.totalSupply());
    }

    function _assertNothingStuck() internal view {
        assertEq(USDC.balanceOf(address(psm)), 0, "psm USDC");
        assertEq(USD8.balanceOf(address(psm)), 0, "psm USD8");
        assertEq(USDC.balanceOf(HOOK_ADDRESS), 0, "hook USDC");
    }

    // ── USDC -> USD8 (Treasury mint) ──────────────────────────────────────
    function test_ExactInUsdcToUsd8_MintsOneToOne() public {
        uint256 idle0 = USDC.balanceOf(TREASURY);
        uint256 supply0 = USD8.totalSupply();
        int256 surplus0 = _surplus();
        _usdcToUsd8ExactIn(1_000e6);
        assertEq(USD8.balanceOf(alice), 1_000e18);
        assertEq(USDC.balanceOf(alice), 999_000e6);
        assertEq(USDC.balanceOf(TREASURY), idle0 + 1_000e6, "USDC lands in Treasury idle");
        assertEq(USD8.totalSupply(), supply0 + 1_000e18);
        assertEq(_surplus(), surplus0, "backing unchanged");
        assertEq(USD8.balanceOf(HOOK_ADDRESS), 0);
        _assertNothingStuck();
    }

    function test_ExactOutUsd8_PaysCeilUsdc_DustStaysInHook() public {
        _swap(false, int256(1_234.5e18)); // want exactly 1234.5 USD8
        assertEq(USD8.balanceOf(alice), 1_234.5e18);
        assertEq(USDC.balanceOf(alice), 1_000_000e6 - 1_234.5e6);
        // Not a multiple of 1e12: pays the ceiling, the < 1e12 wei excess stays in the hook (LitePSM behaviour).
        _swap(false, int256(1e18 + 1));
        assertEq(USD8.balanceOf(alice), 1_234.5e18 + 1e18 + 1);
        assertEq(USDC.balanceOf(alice), 1_000_000e6 - 1_234.5e6 - 1_000_001);
        assertEq(USD8.balanceOf(HOOK_ADDRESS), 1e12 - 1);
        _assertNothingStuck();
    }

    // ── USD8 -> USDC (Treasury redeem) ────────────────────────────────────
    function test_ExactInUsd8ToUsdc_RedeemsOneToOne() public {
        _usdcToUsd8ExactIn(1_000e6);
        int256 surplus0 = _surplus();
        uint256 supply0 = USD8.totalSupply();
        _swap(true, -int256(400e18));
        assertEq(USD8.balanceOf(alice), 600e18);
        assertEq(USDC.balanceOf(alice), 999_400e6);
        assertEq(USD8.totalSupply(), supply0 - 400e18);
        assertEq(_surplus(), surplus0, "backing unchanged");
        _assertNothingStuck();
    }

    function test_ExactOutUsdc_BurnsExactUsd8() public {
        _usdcToUsd8ExactIn(1_000e6);
        _swap(true, int256(250e6)); // want exactly 250 USDC
        assertEq(USDC.balanceOf(alice), 999_250e6);
        assertEq(USD8.balanceOf(alice), 750e18);
        _assertNothingStuck();
    }

    function test_ExactInUsd8WithSubMicroDust_FloorsAndKeepsDust() public {
        _usdcToUsd8ExactIn(10e6);
        _swap(true, -int256(1e18 + 5));
        assertEq(USDC.balanceOf(alice), 1_000_000e6 - 10e6 + 1e6);
        assertEq(USD8.balanceOf(HOOK_ADDRESS), 5, "sub-1e12 remainder kept as dust");
    }

    function test_RedeemBeyondIdle_PullsFromMorphoStrategy() public {
        _usdcToUsd8ExactIn(5_000e6);
        uint256 idle = USDC.balanceOf(TREASURY);
        vm.prank(ADMIN);
        ITreasuryAdmin(TREASURY).depositToStrategy(MORPHO_STRATEGY, idle); // Treasury idle -> 0
        assertEq(USDC.balanceOf(TREASURY), 0);
        _swap(true, -int256(2_000e18));
        assertEq(USDC.balanceOf(alice), 1_000_000e6 - 5_000e6 + 2_000e6, "settled from Morpho");
        _assertNothingStuck();
    }

    // ── quotes match execution ────────────────────────────────────────────
    function test_QuotesMatchExecution() public {
        PoolId id = key.toId();
        assertEq(hook.quote(false, -int256(777e6), id), 777e18, "exact-in USDC");
        assertEq(hook.quote(false, int256(777e18), id), 777e6, "exact-out USD8");
        _usdcToUsd8ExactIn(1_000e6);
        assertEq(hook.quote(true, -int256(300e18), id), 300e6, "exact-in USD8");
        assertEq(hook.quote(true, int256(300e6), id), 300e18, "exact-out USDC");
    }

    function test_QuoteCapsRedeemAtTreasuryIdle() public {
        PoolId id = key.toId();
        uint256 idle = USDC.balanceOf(TREASURY);
        vm.expectRevert(LitePSMAggregator.ExceedsCapacity.selector);
        hook.quote(true, int256(idle + 1), id);
        int256 overMintCap = -int256(psm.MINT_CAPACITY() / 1e12 + 1);
        vm.expectRevert(LitePSMAggregator.ExceedsCapacity.selector);
        hook.quote(false, overMintCap, id);
        (uint256 a0, uint256 a1) = hook.pseudoTotalValueLocked(id);
        assertEq(a0, psm.MINT_CAPACITY(), "USD8 side = mint capacity");
        assertEq(a1, idle, "USDC side = Treasury idle");
    }

    // ── PoolManager float ─────────────────────────────────────────────────
    function test_Float_SeededByPlainPool() public view {
        assertGe(USD8.balanceOf(address(MANAGER)), 20_000e18, "plain pool USD8 is the float");
    }

    function test_Float_RedeemLargerThanFloatReverts() public {
        // Alice buys more USD8 than the PoolManager holds, then tries to sell it all in one swap.
        _usdcToUsd8ExactIn(100_000e6);
        uint256 floatBal = USD8.balanceOf(address(MANAGER));
        vm.expectRevert();
        _swap(true, -int256(floatBal + 1e18));
        // A swap within the float settles.
        _swap(true, -int256(floatBal));
    }

    function test_Float_NoUsd8InPoolManagerMeansNoRedeemSwaps() public {
        _usdcToUsd8ExactIn(10e6);
        deal(address(USD8), address(MANAGER), 0, false); // simulate the plain pool being withdrawn
        vm.expectRevert();
        _swap(true, -int256(1e18));
    }

    // ── safety ────────────────────────────────────────────────────────────
    function test_TreasuryPausedRevertsSwaps() public {
        address registry = ITreasuryAdmin(TREASURY).registry();
        vm.prank(ADMIN);
        IRegistry(registry).setPaused(TREASURY, true);
        vm.expectRevert();
        _usdcToUsd8ExactIn(1e6);
    }

    function test_DistressedReserveRevertsRedeemInsteadOfHaircut() public {
        _usdcToUsd8ExactIn(1_000e6);
        // Unbacked USD8 appears elsewhere: reserve < supply, so Treasury redeem would pay a haircut.
        deal(address(USD8), makeAddr("unbacked"), USD8.totalSupply(), true);
        assertLt(_surplus(), 0);
        vm.expectRevert();
        _swap(true, -int256(100e18));
        // Minting stays 1:1 even when distressed.
        _usdcToUsd8ExactIn(1e6);
    }

    function test_AddLiquidityNotAllowed() public {
        PoolModifyLiquidityTest lp = new PoolModifyLiquidityTest(MANAGER);
        vm.expectRevert();
        lp.modifyLiquidity(
            key, ModifyLiquidityParams({tickLower: -10, tickUpper: 10, liquidityDelta: 1e18, salt: 0}), ""
        );
    }

    function test_OnlyOneCanonicalPoolAndOnlyThisPair() public {
        PoolKey memory second = key;
        second.tickSpacing = 10;
        vm.expectRevert();
        MANAGER.initialize(second, SQRT_PRICE_1_TO_1);
        PoolKey memory wrong = PoolKey(
            Currency.wrap(address(USD8)),
            Currency.wrap(address(0xdAC17F958D2ee523a2206206994597C13D831ec7)),
            0,
            1,
            IHooks(HOOK_ADDRESS)
        );
        vm.expectRevert();
        MANAGER.initialize(wrong, SQRT_PRICE_1_TO_1);
    }

    // ── production router (Universal Router v2.0 + Permit2) ───────────────
    function _routerExactIn(bool zeroForOne, uint128 amountIn, uint128 minOut) internal {
        bytes memory actions = abi.encodePacked(uint8(0x06), uint8(0x0c), uint8(0x0f)); // SWAP_EXACT_IN_SINGLE, SETTLE_ALL, TAKE_ALL
        bytes[] memory params = new bytes[](3);
        params[0] = abi.encode(ExactInputSingleParams(key, zeroForOne, amountIn, minOut, ""));
        (Currency inC, Currency outC) = zeroForOne ? (key.currency0, key.currency1) : (key.currency1, key.currency0);
        params[1] = abi.encode(inC, uint256(amountIn));
        params[2] = abi.encode(outC, uint256(minOut));
        bytes[] memory inputs = new bytes[](1);
        inputs[0] = abi.encode(actions, params);
        vm.prank(alice);
        ROUTER.execute(abi.encodePacked(uint8(0x10)), inputs, block.timestamp + 60); // V4_SWAP
    }

    function test_UniversalRouterBothDirections() public {
        vm.startPrank(alice);
        USDC.approve(address(PERMIT2), type(uint256).max);
        USD8.approve(address(PERMIT2), type(uint256).max);
        PERMIT2.approve(address(USDC), address(ROUTER), type(uint160).max, type(uint48).max);
        PERMIT2.approve(address(USD8), address(ROUTER), type(uint160).max, type(uint48).max);
        vm.stopPrank();
        _routerExactIn(false, 2_500e6, 2_500e18);
        assertEq(USD8.balanceOf(alice), 2_500e18);
        _routerExactIn(true, 1_000e18, 1_000e6);
        assertEq(USD8.balanceOf(alice), 1_500e18);
        assertEq(USDC.balanceOf(alice), 1_000_000e6 - 2_500e6 + 1_000e6);
        _assertNothingStuck();
    }

    // ── fuzz ──────────────────────────────────────────────────────────────
    function testFuzz_RoundTripIsExact(uint256 usdcIn) public {
        usdcIn = bound(usdcIn, 1, 20_000e6); // redeem leg is limited by the ~25k USD8 float
        int256 surplus0 = _surplus();
        _usdcToUsd8ExactIn(usdcIn);
        assertEq(USD8.balanceOf(alice), usdcIn * 1e12);
        _swap(true, -int256(usdcIn * 1e12));
        assertEq(USDC.balanceOf(alice), 1_000_000e6, "round trip returns every USDC");
        assertEq(USD8.balanceOf(alice), 0);
        assertEq(_surplus(), surplus0);
        _assertNothingStuck();
    }

    function test_DirectAdapterCallsAreJustTreasuryMintRedeem() public {
        vm.startPrank(alice);
        USDC.approve(address(psm), 10e6);
        assertEq(psm.sellGem(alice, 10e6), 10e18);
        USD8.approve(address(psm), 10e18);
        assertEq(psm.buyGem(alice, 10e6), 10e18);
        vm.stopPrank();
        assertEq(USDC.balanceOf(alice), 1_000_000e6);
        _assertNothingStuck();
    }
}
