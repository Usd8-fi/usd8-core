// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test, console2} from "forge-std/Test.sol";
import {FtUSDPriceOracle} from "../../src/oracles/FtUSDPriceOracle.sol";

/// @notice Read-only mainnet-fork check of FtUSDPriceOracle against live Flying Tulip contracts.
/// @dev Set MAINNET_RPC_URL (archive) to run; skipped otherwise.
contract FtUSDPriceOracleForkTest is Test {
    uint256 constant FORK_BLOCK = 26_397_790;

    address constant ISSUER_FEED = 0xA69f7a38B6c91a4bc2477f097DC8a1F16DAADFf8; // FtUsdMintRedeemOracleProxy
    address constant USDC_USD = 0x8fFfFfd4AfB6115b954Bd326cbe7B4BA576818f6; // Chainlink USDC/USD
    address constant CURVE_POOL = 0xaFEc61e7A604F8F81F7cab64eC75BFa07c542630; // Curve ftUSD/USDC (NG v7)
    address constant MINT_AND_REDEEM = 0xAa48EcBC843cF7E9A29155D112b8Cb27902bD23C;
    address constant FTUSD_CORE = 0x56c5892B0cF41B792217CCDD208f0FA85B178ca9;
    address constant FTUSD = 0xF7D85EC4E7710f71992752eac2111312e73E9C9C;
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant CHAINLINK_FEED_OWNER = 0x21f73D42Eb58Ba49dDB685dc29D3bF5c0f0373CA;

    FtUSDPriceOracle oracle;

    function setUp() public {
        string memory rpc = vm.envOr("MAINNET_RPC_URL", string(""));
        if (bytes(rpc).length == 0) {
            vm.skip(true);
            return;
        }
        vm.createSelectFork(rpc, FORK_BLOCK);
        oracle = new FtUSDPriceOracle(
            FtUSDPriceOracle.Config({
                issuerFeed: ISSUER_FEED,
                usdcUsdFeed: USDC_USD,
                curvePool: CURVE_POOL,
                mintAndRedeem: MINT_AND_REDEEM,
                ftUsdCore: FTUSD_CORE,
                ftUsd: FTUSD,
                usdc: USDC,
                chainlinkFeedOwner: CHAINLINK_FEED_OWNER,
                maxFeedAge: 25 hours
            })
        );
    }

    function test_LiveInputsAllAvailableAndAnswerIsTheirMinimum() public view {
        (bool iOk, uint256 i, bool nOk, uint256 n, bool cOk, uint256 c) = oracle.inputs();
        console2.log("issuer feed (1e8):", i);
        console2.log("NAV        (1e8):", n);
        console2.log("Curve EMA  (1e8):", c);
        assertTrue(iOk, "issuer");
        assertTrue(nOk, "nav");
        assertTrue(cOk, "curve");

        (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound) =
            oracle.latestRoundData();
        console2.log("answer     (1e8):", uint256(answer));
        console2.log("age (s):", block.timestamp - updatedAt);

        uint256 expected = i < n ? i : n;
        expected = c < expected ? c : expected;
        if (expected > 1e8) expected = 1e8;
        assertEq(uint256(answer), expected);
        assertGt(answer, 0.95e8);
        assertLe(answer, 1e8);
        assertEq(startedAt, updatedAt);
        assertEq(answeredInRound, roundId);
        assertLe(block.timestamp - updatedAt, 36 hours, "within settlement maxOracleStaleness");
    }

    function test_LiveSucceedsAtMinCallGasAndInputsFitCaps() public {
        uint256 g = gasleft();
        oracle.issuerPrice();
        assertLt(g - gasleft(), oracle.ISSUER_GAS_LIMIT() / 2, "issuer gas headroom");
        g = gasleft();
        oracle.navPrice();
        assertLt(g - gasleft(), oracle.NAV_GAS_LIMIT() / 4, "nav gas headroom");
        g = gasleft();
        oracle.curvePrice();
        assertLt(g - gasleft(), oracle.CURVE_GAS_LIMIT() / 2, "curve gas headroom");

        (bool ok,) = address(oracle).staticcall{gas: oracle.MIN_CALL_GAS() + 10_000}(
            abi.encodeWithSignature("latestRoundData()")
        );
        assertTrue(ok);
    }

    function test_CurveOrientationDetected() public view {
        assertTrue(oracle.CURVE_FTUSD_IS_COIN0());
    }
}
