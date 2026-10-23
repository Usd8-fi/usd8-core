import pathlib
import unittest


JOB_API = pathlib.Path(__file__).resolve().parents[2]
ENCLAVE = JOB_API / "src" / "bin" / "enclave.rs"
BUILD_RELEASE = JOB_API / "deploy" / "build-release.sh"
FINALIZE_RELEASE = JOB_API / "deploy" / "finalize-release.sh"


class MeasuredRegistryTest(unittest.TestCase):
    def test_enclave_has_no_registry_fallback(self) -> None:
        source = ENCLAVE.read_text()
        self.assertRegex(source, r'env!\(\s*"USD8_REGISTRY"')
        self.assertNotIn('option_env!("USD8_REGISTRY")', source)
        self.assertNotIn("0x3Fa82eC1842f72c36580D84E03377b10B5E2F590", source)

    def test_release_build_supplies_registry_to_enclave_compilation(self) -> None:
        script = BUILD_RELEASE.read_text()
        self.assertIn('USD8_REGISTRY="$REGISTRY"', script)
        self.assertIn("--bin usd8-tee-enclave", script)

    def test_release_build_serves_all_networks_with_per_network_signers(self) -> None:
        script = BUILD_RELEASE.read_text()
        self.assertIn("JOB_FEATURES=worker,parent\n", script)
        self.assertIn("LAMBDA_FEATURES=lambda,janitor\n", script)
        self.assertNotIn("sepolia,", script)
        self.assertNotIn(",sepolia", script)
        self.assertIn("EXPECTED_SIGNER_MAINNET=${EXPECTED_SIGNER_MAINNET:?", script)
        self.assertIn("EXPECTED_SIGNER_SEPOLIA=${EXPECTED_SIGNER_SEPOLIA:?", script)
        self.assertIn("mainnet and Sepolia must use distinct signers", script)
        self.assertIn('--build-arg "EXPECTED_SIGNER_MAINNET=$EXPECTED_SIGNER_MAINNET"', script)
        self.assertIn('--build-arg "EXPECTED_SIGNER_SEPOLIA=$EXPECTED_SIGNER_SEPOLIA"', script)
        self.assertIn('{chainId: 1, network: "mainnet", signer: $mainnetSigner}', script)
        self.assertIn('{chainId: 11155111, network: "sepolia", signer: $sepoliaSigner}', script)
        self.assertIn('--features "$LAMBDA_FEATURES" --bin usd8-tee-job-lambda', script)
        dockerfile = (JOB_API / "deploy" / "Dockerfile.enclave").read_text()
        self.assertIn('ENV USD8_EXPECTED_SIGNER_MAINNET="$EXPECTED_SIGNER_MAINNET"', dockerfile)
        self.assertIn('ENV USD8_EXPECTED_SIGNER_SEPOLIA="$EXPECTED_SIGNER_SEPOLIA"', dockerfile)

    def test_finalization_binds_the_lane_chain(self) -> None:
        source = FINALIZE_RELEASE.read_text()
        self.assertIn("CHAIN_ID=${CHAIN_ID:?", source)
        self.assertIn("'any(.networks[]; .chainId == $chain)'", source)
        self.assertIn("USD8_CHAIN_ID: $chainId", source)

    def test_release_build_discards_unmanifested_measurements_sidecar(self) -> None:
        script = BUILD_RELEASE.read_text()
        self.assertIn('rm -f "$RELEASE/measurements.json"', script)

    def test_finalization_binds_pcr3_and_kms_principal_to_selected_role(self) -> None:
        source = FINALIZE_RELEASE.read_text()
        self.assertIn('aws iam get-role --role-name "$INSTANCE_ROLE"', source)
        self.assertIn('--pcr3-for-role-arn "$INSTANCE_ROLE_ARN"', source)
        self.assertIn('.Principal.AWS = $roleArn', source)
        self.assertGreaterEqual(
            source.count('["kms:RecipientAttestation:PCR3"] = $pcr3'),
            2,
        )

    def test_finalization_binds_instance_policy_to_selected_kms_key(self) -> None:
        source = FINALIZE_RELEASE.read_text()
        self.assertIn('aws kms describe-key --key-id "$KMS_KEY_ID"', source)
        self.assertIn('--arg kmsKeyArn "$KMS_KEY_ARN"', source)
        self.assertIn('--arg kmsKey "$KMS_KEY_ARN"', source)
        self.assertIn('.Resource = $kmsKeyArn', source)

    def test_finalization_binds_lambda_policy_to_selected_instance_type(self) -> None:
        source = FINALIZE_RELEASE.read_text()
        self.assertIn('--arg instanceType "$INSTANCE_TYPE"', source)
        self.assertIn('select(.Sid == "LaunchTaggedWorkers")', source)
        self.assertIn('.Condition.StringEquals["ec2:InstanceType"]) = $instanceType', source)

    def test_finalization_commits_to_precheck_rpc_without_storing_it(self) -> None:
        source = FINALIZE_RELEASE.read_text()
        self.assertIn('USD8_PRECHECK_RPC_URL=${USD8_PRECHECK_RPC_URL:', source)
        self.assertIn('PRECHECK_RPC_URL_SHA256=', source)
        self.assertIn('USD8_PRECHECK_RPC_URL: $precheckRpcUrlSha256', source)
        self.assertNotIn('USD8_PRECHECK_RPC_URL: $USD8_PRECHECK_RPC_URL', source)

    def test_finalization_supports_score_composition_and_current_runtime_environment(self):
        source = FINALIZE_RELEASE.read_text()
        self.assertIn('SCORE_PACKAGE', source)
        self.assertIn('SCORE_CONFIG_JSON', source)
        self.assertIn('scoreLambda', source)
        self.assertIn('USD8_DEFI_INSURANCE: $defiInsurance', source)
        self.assertIn('deploy-release.py', source)
        self.assertNotIn('RELEASE_DEPLOYED_AND_LIVE_VERIFIED', source)

    def test_finalization_labels_output_as_a_candidate_pending_live_verification(self) -> None:
        source = FINALIZE_RELEASE.read_text()
        self.assertIn('RELEASE_CANDIDATE_CREATED=', source)
        self.assertIn('verify-release.py "%s/release-manifest.json" --live --rpc-url', source)


if __name__ == "__main__":
    unittest.main()
