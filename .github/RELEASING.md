# Releasing

Add a repository Actions secret named `CARGO_REGISTRY_TOKEN` containing a crates.io API token with permission to publish new crates and update `braintrust-api-client` and `braintrust-sdk-rust`. The token's account must own the SDK crate; it will become an owner of the API client on its first publication. The Braintrust bot app secrets are also required to create the release PR and run its CI.

Run **Prepare release** on main with the new version, including a prerelease suffix if needed. Review and merge the resulting PR. When the version change reaches main, **Publish crates** creates a `v<version>` tag at that commit and publishes the API client followed by the SDK.

To prepare a release locally, start from a clean checkout at the current `origin/main` and run `scripts/release.sh prepare <version>`. This pushes a branch and opens or updates the PR using the GitHub CLI.

To publish locally or retry an interrupted release, check out the release commit from main and run `scripts/release.sh publish`. Git push access and Cargo registry credentials are required. The script creates and pushes the tag, then publishes both crates. It skips versions already published, so a retry can continue after a partial release. A tag pointing to another commit stops the release. You can also rerun the failed workflow or run **Publish crates** manually with the existing tag.
