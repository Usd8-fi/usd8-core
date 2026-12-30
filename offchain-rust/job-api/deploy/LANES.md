# TEE lanes: mainnet (online) and Sepolia (local testing)

One codebase, one frontend, **one measured image**, two fully separate lanes. The
same EIF/AMI serves both chains; each lane's job-api Lambda selects its chain with
`USD8_CHAIN_ID`. The enclave resolves the chain's RPC, relay and credential policy
from its compiled-in network table and signs only with that chain's measured signer.

| | Mainnet (online) | Sepolia (local testing only) |
|---|---|---|
| Chain / Registry | 1 / `0x9BfF24a44Bb20F8D1f1dE86EcA56295c5Bb46430` | 11155111 / same address (CREATE3) |
| Lambda `USD8_CHAIN_ID` | `1` | `11155111` |
| Job API Lambda | `usd8-tee-job-api-mainnet` | `usd8-tee-job-api` |
| HTTP API | `usd8-tee-job-mainnet` | `usd8-tee-job-public` |
| HTTP API address (`USD8_JOB_API_URL`) | `https://c8cnx9estd.execute-api.eu-central-1.amazonaws.com` | `https://u3eb72vdu4.execute-api.eu-central-1.amazonaws.com` |
| Job bucket | `usd8-tee-jobs-mainnet-919437049909-eu-central-1` | `usd8-tee-jobs-919437049909-eu-central-1` |
| Lambda / instance roles | `USD8TeeMainnetLambdaRole`, `USD8TeeMainnetInstanceRole` | `USD8TeeLambdaRole`, `USD8TeeInstanceRole` |
| KMS key | `alias/usd8-tee-mainnet-signer-wrap-v1` | `alias/usd8-tee-sepolia-signer-wrap-v2` |
| Bucket secrets | `secrets/signer.bin`, `secrets/drpc.bin` | `secrets/signer.bin` only (keyless RPC; no dRPC capability is issued) |
| Janitor | `usd8-tee-janitor` (shared; terminates by `Project=USD8-TEE` tag) | same |
| Frontend | `usd8.fi` production build (chain 1 compiled in) | `npm run dev` with the env below |

`lanes.json` is the machine-checked form of this table. `verify-release.py` refuses
a final manifest whose Lambda, bucket, KMS key, instance role/profile or Lambda role
differ from its lane's entry (the lane is chosen by `USD8_CHAIN_ID`), and refuses a
lane table in which any of those resources is shared.

## Lane isolation with one image

Both lanes run the same PCR0, so the measurement alone no longer separates them.
Isolation rests on three independent layers:

1. **Encryption context.** Each lane's ciphertexts are wrapped with
   `purpose=<usd8-tee-signer-v1|usd8-tee-drpc-v1>, chainId=<lane chain>`. The
   enclave decrypts with the chain of the job it is processing, so a Sepolia job
   cannot decrypt a mainnet ciphertext even with a misconfigured role or key policy.
2. **Key policy.** Each key's attested-decrypt statement requires PCR0, the lane's
   PCR3 (role-derived) and `kms:EncryptionContext:chainId` = the lane chain.
3. **Distinct resources** enforced by `lanes.json` at release verification.

The enclave additionally refuses a decrypted signer that is not the measured
signer for the job's chain, and its CONNECT proxy reaches only the job chain's RPC.

## Local Sepolia run

```sh
# frontEnd/.env.development.local (gitignored)
VITE_PROTOCOL_CHAIN_ID=11155111
VITE_CLAIM_API_URL=<Sepolia HTTP API endpoint>   # printed by the lane bootstrap
```

`VITE_PROTOCOL_CHAIN_ID` is read only by the dev server; production builds
compile to mainnet, so Sepolia addresses never reach the deployed bundle.

## Promoting an image

There is one build per commit. Promotion reuses the exact artifacts that passed
on Sepolia; nothing is rebuilt for mainnet.

1. **Build and bake once.** `build-release.sh` with `EXPECTED_SIGNER_MAINNET` and
   `EXPECTED_SIGNER_SEPOLIA`, install-only bake, fresh-verify the AMI. The release
   manifest records one `teePcrHash` for both networks.
2. **Sepolia E2E.** `finalize-release.sh` with `CHAIN_ID=11155111` and the Sepolia
   names, apply the Sepolia KMS/instance/Lambda policies, update the Sepolia
   Lambda (code + `USD8_TEE_AMI_ID` + `USD8_CHAIN_ID=11155111`), then
   `setTeePcrHash(<teePcrHash>)` on the Sepolia Registry. Run the E2E.
3. **Mainnet cutover from the same measurement.** `finalize-release.sh` on the
   *same* build directory with `CHAIN_ID=1` and the mainnet names; confirm the
   candidate's `teePcrHash` equals the Sepolia-tested value. Stage KMS key policy
   and instance-role `ImageSha384` as `[old, new]`, add the AMI to the Lambda role
   allowlist, publish the Lambda version, then switch the `live` alias and have
   the operator sign `Registry.setTeePcrHash(<same teePcrHash>)` on mainnet back to
   back. The previous AMI/alias version is the rollback.
4. **HTTP API routes.** Each lane's HTTP API lists its routes explicitly; a new
   Lambda route does nothing until the API has it. Both APIs need `POST /jobs/open`,
   `POST /jobs/open/check`, `POST /jobs/settlement`, `GET /jobs/{jobId}` and
   `GET /settlements/{chainId}/{registry}/{defiInsurance}/{incidentId}/{root}`, all
   on the lane's Lambda integration. Add any missing route before switching the
   frontend that calls it.

Both `setTeePcrHash` calls carry the **same value from the same manifest**. After
promotion the two Registries report identical `teePcrHash`; differing values mean
the lanes run different images (the pre-multi-network state, e.g. `0x40b5…` on
mainnet vs `0x4855…` on Sepolia) and must be reconciled before the next release.

### One-time migration for the chain-bound encryption context

Ciphertexts wrapped before this release (`secrets/signer.bin`, `secrets/drpc.bin`)
carry only `purpose`. This image reads `secrets/signer-v2.bin` (and, on mainnet,
`secrets/drpc-v2.bin`) wrapped with `purpose` **and** `chainId`. Create them with
`kms:ReEncrypt` so the plaintext never leaves KMS and the signer addresses are
unchanged (no `setTeeSigner`):

1. Temporarily grant the operator `kms:ReEncryptFrom`/`kms:ReEncryptTo` on the lane
   key.
2. `aws kms re-encrypt --source-encryption-context purpose=<p>
   --destination-encryption-context purpose=<p>,chainId=<lane chain>
   --destination-key-id <lane key>` for each blob; upload as the `-v2` object.
3. Remove the grant.

Leave the v1 objects in place until the lane has switched and the rollback window
is over, then delete them. During a staged mainnet cutover the key policy needs
**two** attested-decrypt statements: the old one (old PCR0, no `chainId`
condition) for the serving image and the new one (new PCR0 + `chainId`) for the
candidate; a single `[old, new]` PCR0 list with the `chainId` condition would lock
the serving image out. Sepolia has no dRPC v2 object.
