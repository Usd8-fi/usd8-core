# USD8 Decision Trade-offs

This document records major architectural and economic trade-offs that USD8 knowingly accepts for the current version. It is not a list of minor findings or ordinary admin privileges.

## Complete

### 1. Unfinalized claim allocations are not redistributed

Settlement allocates each claimant a maximum payout before users finalize. A claimant may choose not to finalize or may fail to do so before the deadline.

- Their allocation remains unpaid and stays with the cover pools.
- Other claimants do not receive a second calculation or redistribution.
- Recomputing after every missed finalization would add another settlement round and make payouts non-final.

**Accepted trade-off:** a non-finalizing claimant can reduce capital utilization for that incident, but cannot take the unused funds.

### Settlement inherits governance-selected oracle policy

Pool-asset USD feeds and the global maximum staleness are timelock-controlled Registry state snapshotted at incident open. This removes an uncommitted operator configuration, but settlement correctness inherits feed implementation, heartbeat, deviation, upgrade, and archive-RPC availability risks. Feed and staleness changes are blocked during an active incident, and missing or invalid historical values fail closed.

**Accepted trade-off:** governance can change valuation policy between incidents; it cannot change the policy for an incident already open.

### 2. Treasury strategies inherit external ERC-4626 risks

Treasury USDC may be deployed into approved external ERC-4626 vaults. USD8 does not attempt to reproduce or fully isolate their liquidity, accounting, governance, oracle, or smart-contract risks.

- A donation or inflation manipulation may make a deployment revert even though value-short deposits are rejected.
- A strategy can become illiquid and temporarily block redemptions that require its funds.
- Governance must use established, deeply liquid vaults and keep less-liquid strategies later in the withdrawal queue.

**Accepted trade-off:** using vetted external yield infrastructure avoids building another lending system, but USD8 inherits part of that infrastructure's risk and availability.

### 3. Strategy accounting fails closed

Treasury reserve accounting directly reads every approved strategy's `totalAssets()`. One reverting strategy can therefore block reserve reads, minting, redemption, and harvesting.

- Silently ignoring a failed strategy would overstate or understate USD8 backing without a trustworthy value.
- Timelock can force-remove the broken strategy to recover protocol liveness.
- Force-removing a funded strategy excludes its assets from reserve accounting and may orphan recoverable funds, making USD8 appear undercollateralized.

**Accepted trade-off:** uncertain reserves stop the system rather than being guessed; emergency recovery may recognize a strategy as lost.

### 4. Incident opening uses each token's official conversion rate

Whether an incident can open is measured from the insured token's official conversion rate, as reported by its own team. The positions behind these tokens change all the time, so USD8 cannot reliably track and value them independently.

**Accepted trade-off:** a loss that the official rate does not reflect does not trigger incident opening.

### 5. Payouts depend on insurance score, not claim size

A claimant's share of the payout budget depends on their insurance score. Someone with a high score is entitled to the share of protection that score gives them, even if they do not need all of it.

The score is spent only when the claimant accepts the payout. Declining it, or never finalizing, returns the score and the escrow, and the unused share stays in the cover pools (see 1).

**Accepted trade-off:** a small claim with a high score can reduce the share available to other claimants, and can do so again in a later incident if the payout was not accepted.

### 6. sPENDLE price pool uses 550 observation slots

The Uniswap V3 PENDLE/WETH pool used by the sPENDLE price oracle was set to 550 observation slots before listing.

**Accepted trade-off:** fewer slots mean a shorter minimum price history. The risk is considered low.

### 7. sUSD8 yield can be shared by just-in-time deposits

Profit forwarded to sUSD8 is released into the share price over time by Morpho's `maxRate`, about 11% APR at most. Someone who deposits after a distribution earns the same rate as existing holders while it is released.

- No one can take more than that rate, and no deposit can release the profit at once.
- A fixed release period was rejected: `receiveProfitDistribution` is open to anyone, so a zero-value call could restart the period and delay the yield.

**Accepted trade-off:** new deposits dilute the yield still being released, as in most vaults that stream rewards.

### 8. A new token is listed only after its price adapter has 13 days of history

Settlement values an insured token over the 7 days before the reference block, and the reference block can be up to 6 days old. A price adapter younger than that has no value for the earliest blocks, so an incident could open but never settle.

- The enclave cannot open an incident while the adapter is younger than about 7 days. Between 7 and 13 days it can open one that may not settle.
- The rule is therefore to list a token only once both the token and its price adapter are at least 93,600 blocks old, about 13 days. If the reference-block age or the lookback setting changes, this number changes with them.
- Neither the contract nor the enclave enforces this. If the rule is missed, claimants get their escrow and bond back, but no payout until the incident is reopened.

**Accepted trade-off:** a newly deployed adapter delays a listing by about 13 days, in exchange for not adding another check to the enclave.

### 9. One settlement can hold about 170,000 claims

All claims of an incident are settled together in one result file of at most 64 MB, which holds about 170,000 claims. The contract does not limit the number of claims.

- Real use is far below this. Someone would have to file that many tiny claims on purpose, which costs gas for each one and locks a bond of 10 USD8 per claim until the incident is over. When an incident is not settled, all bonds and escrows are returned.
- A limit in the contract was rejected: tiny claims could use it up and lock real claimants out.
- If it happens, the settlement can be computed outside the enclave and signed by a backup signer, if one was authorized before the incident. Claimants then need another way to get their payout proofs.

**Accepted trade-off:** an attacker willing to pay for it can stop an incident from settling the normal way.
