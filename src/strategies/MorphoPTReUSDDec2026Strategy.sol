// SPDX-License-Identifier: BUSL-1.1

//  __  __   ______   ______   ______
// /_/\/_/\ /_____/\ /_____/\ /_____/\
// \:\ \:\ \\::::_\/_\:::_ \ \\:::_:\ \
//  \:\ \:\ \\: \/___/\\:\ \ \ \\:\_\:\ \
//   \:\ \:\ \\_::._\:\\:\ \ \ \\::__:\ \
//    \:\_\:\ \ /____\:\\:\\/.:| |\:\_\:\ \
//     \_____\/ \_____\/ \____/_/ \_____\/

pragma solidity 0.8.28;

import {IMorpho, Id, MarketParams} from "vault-v2/lib/morpho-blue/src/interfaces/IMorpho.sol";
import {Registry} from "../Registry.sol";
import {MorphoMarketStrategy} from "./MorphoMarketStrategy.sol";

/// @title MorphoPTReUSDDec2026Strategy
/// @notice Lends Treasury USDC into the Ethereum Morpho market
///         USDC / PT-reUSD-10DEC2026 (91.5% LLTV).
/// @dev Mainnet only. Every market parameter is a reviewed constant and the
///      constructor checks they hash to {EXPECTED_MARKET_ID}. The market keeps
///      working after the PT matures on 2026-12-10; moving to a later maturity
///      means deploying and approving a new strategy.
/// @custom:security-contact rick@usd8.fi
contract MorphoPTReUSDDec2026Strategy is MorphoMarketStrategy {
    /// @notice Morpho singleton on Ethereum.
    address public constant MORPHO_BLUE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;

    /// @notice USDC, the market's loan token.
    address public constant LOAN_TOKEN = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;

    /// @notice PT-reUSD-10DEC2026, the market's collateral.
    address public constant PT_REUSD_10DEC2026 = 0xeCfaFdC7741323a945A163ed068B5a3C43483957;

    /// @notice The market's PT-reUSD/USDC oracle.
    address public constant MARKET_ORACLE = 0x217d6DdCDB95112C51657F6270e8C079CFDB51f0;

    /// @notice Morpho's AdaptiveCurveIrm.
    address public constant MARKET_IRM = 0x870aC11D48B15DB9a138Cf899d20F13F79Ba00BC;

    /// @notice Liquidation LTV, 91.5%.
    uint256 public constant MARKET_LLTV = 0.915e18;

    /// @notice Reviewed id of the market.
    Id public constant EXPECTED_MARKET_ID = Id.wrap(0x1e9d614631a7df0ec07fb05b2c8cb2491575fd1a63a33bf187a6afb295a4fc64);

    /// @param _treasury The Treasury contract that owns this strategy.
    /// @param _registry Shared role and pause registry.
    constructor(address _treasury, Registry _registry)
        MorphoMarketStrategy(
            _treasury,
            _registry,
            IMorpho(MORPHO_BLUE),
            MarketParams({
                loanToken: LOAN_TOKEN,
                collateralToken: PT_REUSD_10DEC2026,
                oracle: MARKET_ORACLE,
                irm: MARKET_IRM,
                lltv: MARKET_LLTV
            }),
            EXPECTED_MARKET_ID
        )
    {}
}
