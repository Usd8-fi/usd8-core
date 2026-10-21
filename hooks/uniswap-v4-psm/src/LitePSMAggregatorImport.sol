// SPDX-License-Identifier: MIT
pragma solidity 0.8.29;

// Compiles Uniswap Labs' LitePSMAggregator from the pinned submodule, byte-for-byte
// unchanged (lib/v4-hooks-public @ 04827f7, the commit of the live USDS deployment).
// Nothing in this file changes it; it only makes it part of this project's build.
import {LitePSMAggregator} from "v4-hooks-public/src/aggregator-hooks/implementations/LitePSM/LitePSMAggregator.sol";
