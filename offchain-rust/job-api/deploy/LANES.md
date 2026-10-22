# TEE lanes: mainnet (online) and Sepolia (local testing)

One codebase, one frontend, two fully separate TEE lanes. Nothing in the
Sepolia lane names a mainnet resource, so a Sepolia test can never touch the
live service.

| | Mainnet (online) | Sepolia (local testing only) |
|---|---|---|
| Chain / Registry | 1 / `0x9BfF24a44Bb20F8D1f1dE86EcA56295c5Bb46430` | 11155111 / same address (CREATE3) |
| Build | `NETWORK=mainnet` | `NETWORK=sepolia` |
| Job API Lambda | `usd8-tee-job-api-mainnet` | `usd8-tee-job-api` |
| HTTP API | `usd8-tee-job-mainnet` | `usd8-tee-job-public` |
| Job bucket | `usd8-tee-jobs-mainnet-919437049909-eu-central-1` | `usd8-tee-jobs-919437049909-eu-central-1` |
| Lambda / instance roles | `USD8TeeMainnetLambdaRole`, `USD8TeeMainnetInstanceRole` | `USD8TeeLambdaRole`, `USD8TeeInstanceRole` |
| KMS key | `alias/usd8-tee-mainnet-signer-wrap-v1` | `alias/usd8-tee-sepolia-signer-wrap-v2` |
| Janitor | `usd8-tee-janitor` (shared; terminates by `Project=USD8-TEE` tag) | same |
| Frontend | `usd8.fi` production build (chain 1 compiled in) | `npm run dev` with the env below |

The committed policy templates in this directory carry the Sepolia names;
`finalize-release.sh` substitutes the AMI, instance type and KMS key ARN. The
mainnet lane uses the same templates with the mainnet names substituted.

## Local Sepolia run

```sh
# frontEnd/.env.development.local (gitignored)
VITE_PROTOCOL_CHAIN_ID=11155111
VITE_CLAIM_API_URL=<Sepolia HTTP API endpoint>   # printed by the lane bootstrap
```

`VITE_PROTOCOL_CHAIN_ID` is read only by the dev server; production builds
compile to mainnet, so Sepolia addresses never reach the deployed bundle.

## Promoting an image

1. Build, bake and E2E the commit on the Sepolia lane (new AMI, new
   `teePcrHash`, Sepolia signer).
2. Rebuild the same commit with `NETWORK=mainnet` (measurements differ: the
   RPC and chain policy are compiled in), bake, fresh-verify.
3. Cut the mainnet lane over as one step: KMS key policy + instance-role PCR0,
   job-api AMI allowlist + `USD8_TEE_AMI_ID`, then the operator signs
   `Registry.setTeePcrHash` on mainnet. The previous AMI is kept as rollback.

Until step 3 runs, mainnet keeps serving the current image.
