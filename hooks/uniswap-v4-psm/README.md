# USD8 Uniswap v4 PSM hook

1:1 USDC <-> USD8 swaps on Uniswap v4, settled by USD8 Treasury mint and redeem.

- **Hook:** Uniswap Labs' `LitePSMAggregator`, unmodified, from `lib/v4-hooks-public`
  pinned at `04827f7` (the commit of Uniswap's live USDS hooks). Built with the settings
  in `foundry.toml`, its bytecode matches Uniswap's live `LitePSMAggregator`
  (`0x9599b4ac425b4d18cefe08467bbf48e3c08da888`) byte for byte, apart from constructor immutables.
- **Adapter:** `src/USD8TreasuryPSM.sol` presents the USD8 Treasury through Sky's `ILitePSM`
  interface, so the hook talks to it as if it were a LitePSM.

This is a separate Foundry project from usd8core: it needs solc 0.8.29, EVM prague,
200 optimizer runs and no metadata hash to match Uniswap's build, and pins its own
dependencies. The root `forge build` / `forge test` do not include it.

```sh
cd hooks/uniswap-v4-psm
git submodule update --init --recursive lib/v4-hooks-public
forge build
FORK_RPC=<mainnet RPC> forge test   # mainnet fork against the live Treasury
```

Redeem swaps (USD8 -> USDC) need USD8 held by the Uniswap v4 PoolManager, because the
hook takes the input before the router settles it. A plain USD8/USDC v4 LP pool provides it.
