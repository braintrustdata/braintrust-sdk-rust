# Integration test traces

The integration tests using the shared mock server can also send their trace rows to a Braintrust project's logs. Set `BRAINTRUST_TEST_MIRROR_PROJECT_ID` to the destination project ID and `BRAINTRUST_API_KEY` to a key with access to that project before running `cargo test`. To use a backend other than `https://api.braintrust.dev`, set `BRAINTRUST_TEST_MIRROR_API_URL` to its API URL.

The mock still receives the original requests and controls the test responses. Mirrored `/logs3` rows are routed to the chosen project's logs, including rows originally sent to mocked experiments. Uploads run independently of mock responses and are drained when the mock fixture is dropped. Mirrored row and span IDs are isolated per fixture while preserving relationships and updates. Mirroring failures are printed to test output and do not change mock behavior; use `cargo test -- --nocapture` to see them for passing tests. Other mock endpoints, overflow uploads, and tests that do not use the shared server are not mirrored. Test data persists in the destination project, so use a dedicated project.

CI mirrors the Ubuntu stable test run to `sdk-rust-tests` when the `BRAINTRUST_API_KEY` Actions secret is available. Runs without the secret, including pull requests from forks, run without mirroring.
