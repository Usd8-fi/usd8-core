# Settlement rule-set versions

`CONFIG_VERSION` (`src/config.rs`) names the settlement rule set. It is part of the
config commitment, so every artifact's `configHash` identifies the rules that
produced its root. Bump it whenever settlement output for identical chain state can
change; `tests/engine.rs::settlement_rules_are_pinned_to_the_config_version` pins
golden outputs to the current version and fails on an unversioned rule change.

| Version | Rules | First release |
| --- | --- | --- |
| 5.0.0 | Baseline beta settlement rules. | `1c6377a` and earlier |
| 5.1.0 | Cover pools whose asset is the insured token are excluded from the incident budget (zero balance; kept in the pool arrays for snapshot parity; verifier rejects nonzero payouts from them; artifact lists `excludedPools`). | multi-network release (this version) |
| 5.2.0 | Every settlement USD price (the insured token's underlying and each cover-pool asset) is the median of oracle readings taken every `sampleStepBlocks` over the `twapBlocks` ending at the claim-deadline block, instead of one reading at that block. The window is the Registry's `incidentOpenPriceConfig` at the incident's open block (24h sampled hourly by default). Every reading must pass the existing oracle checks at its own block; a reading whose oracle call reverts or fails those checks is skipped, and the price is the median of the rest provided at least two thirds of the window (16 of 24) is usable, otherwise settlement fails. RPC, node and decoding failures are never skipped. A cover pool excluded from the incident (5.1.0) is no longer priced: its USD feed and token metadata are not read. | unreleased |
| 5.3.0 | The holding check uses the lowest balance at the end of any block in the window. Before, a balance that left and came back within one block also counted as lower. Scores are unaffected: they only ever counted whole blocks. History is read in ranges of up to 100,000 blocks instead of 1,000, and the 1,000-result limit is gone. Both were part of the config commitment, so `configHash` changes; `bootstrapConfig.logResultCap` no longer exists. | unreleased |

## Which image is live

The contract is the source of truth: read `Registry.teePcrHash()` for the image that new
incidents will use, and `DefiInsurance.incidents(id).teePcrHash` for a past one. Do not copy
the live value into documentation. The table below is history, not current state.

## Known mislabelled release

The circular-pool exclusion landed in `69b034a` without a version bump, so images
built from `69b034a` up to this release report `configVersion` 5.0.0 while applying
the 5.1.0 rules. Tooling reproducing a root must select the rule set by the
artifact's `teePcrHash`, not by `configVersion`:

| teePcrHash | Source | Network use | Rules actually applied |
| --- | --- | --- | --- |
| `0x40b543dcdbff1571fd7314c11ec8a4f1bf7be2893e07537bea724e55d8aa9551` | `0057b276` | mainnet (earlier) | 5.0.0 (correctly labelled) |
| `0x4855590c1c1d947a2274851ac93a847b5c05267bc236eed8696dc62dacf00a74` | `5bd40df2` | Sepolia (earlier) | 5.1.0 (labelled 5.0.0) |
| `0x0a9eb1ce87520d8840ca6f252b62d178f0b3292ac5a7dc7749e560a2177bf478` | `bcdcc2c4` | built, never set on-chain | 5.1.0 (labelled 5.0.0) |

No mainnet root was produced under a mislabelled rule set.

Artifacts with `"excludedPools"` present are always 5.1.0 rules regardless of label.
