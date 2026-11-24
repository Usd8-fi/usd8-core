// SPDX-License-Identifier: BUSL-1.1
pragma solidity 0.8.28;

import {Test, console2} from "forge-std/Test.sol";
import {SPendleOracle} from "../../src/oracles/SPendleOracle.sol";

/// @notice Read-only mainnet-fork check of SPendleOracle (sPENDLE rate + PENDLE/USD).
/// @dev Set MAINNET_RPC_URL (archive) to run; skipped otherwise.
contract SPendleOracleForkTest is Test {
    address constant POOL = 0x57aF956d3E2cCa3B86f3D8C6772C03ddca3eAacB; // Uniswap V3 PENDLE/WETH 0.3%
    address constant FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984; // Uniswap V3 factory
    address constant PENDLE = 0x808507121B80c02388fAd14726482e061B8da827;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant ETH_USD = 0x5f4eC3Df9cbd43714FE2740f5E3616155c5b8419; // Chainlink ETH/USD
    address constant CHAINLINK_FEED_OWNER = 0x21f73D42Eb58Ba49dDB685dc29D3bF5c0f0373CA;
    address constant SPENDLE = 0x999999999991E178D52Cd95AFd4b00d066664144;

    SPendleOracle oracle;

    function setUp() public {
        string memory rpc = vm.envOr("MAINNET_RPC_URL", string(""));
        if (bytes(rpc).length == 0) {
            vm.skip(true);
            return;
        }
        uint256 forkBlock = vm.envOr("PENDLE_FORK_BLOCK", uint256(0));
        if (forkBlock == 0) vm.createSelectFork(rpc);
        else vm.createSelectFork(rpc, forkBlock);
        oracle = new SPendleOracle(
            SPendleOracle.Config({
                sPendle: SPENDLE,
                pool: POOL,
                factory: FACTORY,
                pendle: PENDLE,
                weth: WETH,
                ethUsdFeed: ETH_USD,
                chainlinkFeedOwner: CHAINLINK_FEED_OWNER
            })
        );
    }

    function test_LivePendleUsd() public view {
        (uint256 price, uint256 shortTwap, uint256 longWindow) = oracle.twapInputs();
        (, int256 answer,, uint256 updatedAt,) = oracle.latestRoundData();
        console2.log("block", block.number);
        console2.log("short TWAP WETH/PENDLE (1e18)", shortTwap);
        console2.log("min TWAP   WETH/PENDLE (1e18)", price);
        console2.log("long window used (s)", longWindow);
        console2.log("oldest observation age (s)", oracle.oldestObservationAge());
        console2.log("PENDLE/USD answer (1e8)", uint256(answer));
        assertGt(answer, 0.3e8);
        assertLt(answer, 20e8);
        assertLe(block.timestamp - updatedAt, 2 hours, "ETH/USD heartbeat is 1h");
        assertGe(longWindow, 30 minutes);
    }

    function test_LiveBackingRate() public view {
        uint256 r = oracle.rate();
        console2.log("sPENDLE backing rate (1e18)", r);
        assertEq(r, 1e18, "sPENDLE is fully backed today");
    }

    function test_GasForSettlementCall() public view {
        uint256 g = gasleft();
        oracle.latestRoundData();
        console2.log("latestRoundData gas", g - gasleft());
        g = gasleft();
        oracle.rate();
        console2.log("rate gas", g - gasleft());
    }
}
