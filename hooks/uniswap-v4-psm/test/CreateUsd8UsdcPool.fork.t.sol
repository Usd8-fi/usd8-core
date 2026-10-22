// SPDX-License-Identifier: MIT
pragma solidity 0.8.29;

import {Test} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IERC721} from "@openzeppelin/contracts/token/ERC721/IERC721.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {PoolKey} from "@uniswap/v4-core/src/types/PoolKey.sol";
import {PoolId} from "@uniswap/v4-core/src/types/PoolId.sol";
import {StateLibrary} from "@uniswap/v4-core/src/libraries/StateLibrary.sol";
import {TickMath} from "@uniswap/v4-core/src/libraries/TickMath.sol";
import {SwapParams} from "@uniswap/v4-core/src/types/PoolOperation.sol";
import {PoolSwapTest} from "@uniswap/v4-core/src/test/PoolSwapTest.sol";
import {IPositionManager} from "@uniswap/v4-periphery/src/interfaces/IPositionManager.sol";
import {CreateUsd8UsdcPool} from "../script/CreateUsd8UsdcPool.s.sol";

/// Mainnet fork: runs the pool script exactly as broadcast, against the live Treasury,
/// PoolManager and PositionManager.
contract CreateUsd8UsdcPoolForkTest is Test {
    using StateLibrary for IPoolManager;

    IPoolManager constant PM = IPoolManager(0x000000000004444c5dc75cB358380D2e3dE08A90);
    IPositionManager constant POSM = IPositionManager(0xbD216513d74C8cf14cf4747E6AaA6420FF64ee9e);
    IERC20 constant USD8 = IERC20(0x2fE01f5E235eeaB9045066f873f531dE20f31947);
    IERC20 constant USDC = IERC20(0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48);
    address constant TREASURY = 0x0EaE2d44dfeb2154F60CD702Dc2C9c5aBb090F05;
    address constant ADMIN = 0xB2E999D531D45a9115dA7706adFc651999f3c1F1;

    CreateUsd8UsdcPool script;
    PoolId id;

    function setUp() public {
        vm.createSelectFork(vm.envOr("FORK_RPC", string("https://ethereum-rpc.publicnode.com")));
        script = new CreateUsd8UsdcPool();
        id = script.poolKey().toId();
        deal(address(USDC), ADMIN, 20_500e6);
        vm.setEnv("SENDER", vm.toString(ADMIN));
    }

    function _run() internal returns (uint256 firstTokenId) {
        firstTokenId = POSM.nextTokenId();
        script.run();
    }

    function test_CreatesPoolAt1to1WithTwoPositions() public {
        (uint160 before,,,) = PM.getSlot0(id);
        assertEq(before, 0, "pool must not exist yet");
        uint256 pmUsd8Before = USD8.balanceOf(address(PM));
        uint256 pmUsdcBefore = USDC.balanceOf(address(PM));
        uint256 supplyBefore = USD8.totalSupply();
        uint256 treasuryUsdcBefore = USDC.balanceOf(TREASURY);

        uint256 tokenId = _run();

        (uint160 sqrtPrice, int24 tick,,) = PM.getSlot0(id);
        assertEq(sqrtPrice, 79228162514264337593543, "price exactly 1:1");
        assertEq(tick, -276325);

        // Two NFTs, both owned by the admin, liquidity as planned.
        assertEq(IERC721(address(POSM)).ownerOf(tokenId), ADMIN);
        assertEq(IERC721(address(POSM)).ownerOf(tokenId + 1), ADMIN);
        assertGt(POSM.getPositionLiquidity(tokenId), 0);
        assertGt(POSM.getPositionLiquidity(tokenId + 1), 0);

        uint256 usd8In = USD8.balanceOf(address(PM)) - pmUsd8Before;
        uint256 usdcIn = USDC.balanceOf(address(PM)) - pmUsdcBefore;
        emit log_named_decimal_uint("USD8 deposited", usd8In, 18);
        emit log_named_decimal_uint("USDC deposited", usdcIn, 6);
        assertApproxEqAbs(usd8In, 10_000e18, 20e18, "~10k USD8");
        assertApproxEqAbs(usdcIn, 9_950e6, 20e6, "~9.95k USDC (1:1 is 0.03 ticks below the range centre)");
        // 50/50 by value.
        assertApproxEqAbs(usd8In / 1e12 * 100 / (usd8In / 1e12 + usdcIn), 50, 1);

        // USD8 was minted 1:1 into the Treasury, nothing else changed hands.
        assertEq(USD8.totalSupply() - supplyBefore, usd8In + (USD8.balanceOf(ADMIN)));
        assertEq(USDC.balanceOf(TREASURY) - treasuryUsdcBefore, (usd8In + USD8.balanceOf(ADMIN)) / 1e12);
        assertLt(USD8.balanceOf(ADMIN), 1e12, "only sub-micro USD8 dust left with sender");
        assertEq(USDC.balanceOf(address(POSM)), 0);
        assertEq(USD8.balanceOf(address(POSM)), 0);
        emit log_named_decimal_uint("USDC left with sender", USDC.balanceOf(ADMIN), 6);
    }

    function test_SwapsBothWaysNearOneDollar() public {
        _run();
        PoolSwapTest router = new PoolSwapTest(PM);
        address trader = makeAddr("trader");
        deal(address(USDC), trader, 5_000e6);
        vm.startPrank(trader);
        USDC.approve(address(router), type(uint256).max);
        USD8.approve(address(router), type(uint256).max);
        PoolKey memory key = script.poolKey();
        PoolSwapTest.TestSettings memory s = PoolSwapTest.TestSettings({takeClaims: false, settleUsingBurn: false});
        // Buy 1,000 USD8 with USDC, then sell it back.
        router.swap(key, SwapParams(false, -int256(1_000e6), TickMath.MAX_SQRT_PRICE - 1), s, "");
        uint256 got = USD8.balanceOf(trader);
        emit log_named_decimal_uint("USD8 for 1,000 USDC", got, 18);
        assertGt(got, 999e18);
        router.swap(key, SwapParams(true, -int256(got), TickMath.MIN_SQRT_PRICE + 1), s, "");
        emit log_named_decimal_uint("USDC back", USDC.balanceOf(trader), 6);
        assertGt(USDC.balanceOf(trader), 4_999e6);
        vm.stopPrank();
    }

    function test_RevertsIfPoolAlreadyInitialisedAtAnotherPrice() public {
        PM.initialize(script.poolKey(), TickMath.getSqrtPriceAtTick(-276200)); // ~1.0125
        vm.expectRevert(bytes("pool exists at a price other than 1:1"));
        script.run();
    }

    function test_UsesExistingUsd8BeforeMinting() public {
        deal(address(USD8), ADMIN, 4_000e18, true); // pretend the sender already holds 4k USD8
        CreateUsd8UsdcPool.Plan memory p = script.plan(ADMIN, 9_500e18, 9_500e6, 500e18, 500e6);
        assertApproxEqAbs(p.usdcToMint, 6_000e6, 20e6, "mints only the missing ~6k");
    }

    /// A buy large enough to empty the tight range keeps filling against the backstop at a worse
    /// price. Once every USD8 is bought, nothing more trades: the swap takes only what exists, but
    /// the pool's recorded price runs to Uniswap's maximum tick until someone sells USD8 back in.
    function test_LargeBuyRunsIntoBackstopThenStops() public {
        uint256 pmUsd8Start = USD8.balanceOf(address(PM));
        _run();
        uint256 pmUsdcAfterSeed = USDC.balanceOf(address(PM));
        PoolSwapTest router = new PoolSwapTest(PM);
        address whale = makeAddr("whale");
        deal(address(USDC), whale, 100_000e6);
        vm.startPrank(whale);
        USDC.approve(address(router), type(uint256).max);
        PoolKey memory key = script.poolKey();
        PoolSwapTest.TestSettings memory s = PoolSwapTest.TestSettings({takeClaims: false, settleUsingBurn: false});

        // 1) 9,000 USDC: still inside 0.999-1.001 (the main range holds ~9,500 USD8).
        router.swap(key, SwapParams(false, -int256(9_000e6), TickMath.MAX_SQRT_PRICE - 1), s, "");
        uint256 got1 = USD8.balanceOf(whale);
        (, int24 tick1,,) = PM.getSlot0(id);
        emit log_named_decimal_uint("USD8 for first 9,000 USDC", got1, 18);
        emit log_named_int("tick after", tick1);
        assertGt(got1, 8_985e18, "under 0.2% worse than 1:1");
        assertLe(tick1, -276314, "still inside the main range");

        // 2) 700 more: uses up the main range and continues into the backstop at a worse price.
        router.swap(key, SwapParams(false, -int256(700e6), TickMath.MAX_SQRT_PRICE - 1), s, "");
        uint256 got2 = USD8.balanceOf(whale) - got1;
        (, int24 tick2,,) = PM.getSlot0(id);
        emit log_named_decimal_uint("USD8 for next 700 USDC", got2, 18);
        emit log_named_int("tick after", tick2);
        assertGt(tick2, -276314, "price now above the main range");
        assertLt(tick2, -276122, "inside the backstop");
        assertLt(got2, 700e18, "worse than 1:1");
        assertGt(got2, 686e18, "slippage bounded by the backstop (<2%)");

        // 3) 50,000 USDC: only the remaining ~300 USD8 can be bought. The swap stops there, the
        //    whale keeps the rest of the USDC, and the recorded price jumps to the max tick.
        uint256 usdcBefore = USDC.balanceOf(whale);
        uint256 usd8Before = USD8.balanceOf(whale);
        router.swap(key, SwapParams(false, -int256(50_000e6), TickMath.MAX_SQRT_PRICE - 1), s, "");
        uint256 spent3 = usdcBefore - USDC.balanceOf(whale);
        uint256 got3 = USD8.balanceOf(whale) - usd8Before;
        (, int24 tick3,,) = PM.getSlot0(id);
        emit log_named_decimal_uint("USDC actually spent of 50,000", spent3, 6);
        emit log_named_decimal_uint("USD8 received", got3, 18);
        emit log_named_int("tick after", tick3);
        assertLt(spent3, 400e6, "only the backstop remainder was tradable");
        assertLt(spent3, got3 / 1e12 * 103 / 100, "paid at most ~2% over 1:1 for it");
        assertGt(tick3, -276122, "price beyond the backstop: no liquidity above");
        assertApproxEqAbs(USD8.balanceOf(address(PM)) - pmUsd8Start, 0, 1e15, "pool holds no USD8 beyond dust");
        assertApproxEqAbs(USDC.balanceOf(address(PM)) - pmUsdcAfterSeed, 10_000e6, 150e6, "~10k USDC paid in total");

        // 4) Selling USD8 back fills first at the backstop's top (~1.02 USDC per USD8), so anyone
        //    who mints at the Treasury for $1 earns ~2% restoring the pool, and the price returns.
        USD8.approve(address(router), type(uint256).max);
        usdcBefore = USDC.balanceOf(whale);
        router.swap(key, SwapParams(true, -int256(100e18), TickMath.MIN_SQRT_PRICE + 1), s, "");
        uint256 usdcFor100 = USDC.balanceOf(whale) - usdcBefore;
        (, int24 tick4,,) = PM.getSlot0(id);
        emit log_named_decimal_uint("USDC for selling 100 USD8 after the sweep", usdcFor100, 6);
        emit log_named_int("tick after", tick4);
        assertGt(usdcFor100, 101e6, "sold above $1.01");
        assertLt(tick4, -276122, "price back inside the backstop");
        vm.stopPrank();
    }
}
