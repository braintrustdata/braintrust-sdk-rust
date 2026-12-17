#!/bin/bash
# Prepare a release PR or publish the checked-out release commit.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(dirname "$SCRIPT_DIR")"
cd "$ROOT"

package_version() {
    awk '
        /^\[/ { in_package = ($0 == "[package]") }
        in_package && /^version = "[^"]+"$/ {
            value = $0; sub(/^version = "/, "", value); sub(/"$/, "", value)
            print value; count++
        }
        END { if (count != 1) exit 1 }
    ' "$@"
}

validate_version() {
    # SemVer without build metadata; numeric prerelease identifiers cannot have leading zeroes.
    local semver='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)(\.(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?$'
    if [[ ! "$1" =~ $semver ]]; then
        echo "Invalid release version: $1" >&2
        exit 1
    fi
}

current_version() {
    local current client dependency
    current=$(package_version Cargo.toml)
    client=$(package_version crates/braintrust-api-client/Cargo.toml)
    dependency=$(awk '
        /^braintrust-api-client = \{ version = "=[^"]+", path = "crates\/braintrust-api-client" \}$/ {
            value = $0; sub(/^braintrust-api-client = \{ version = "=/, "", value)
            sub(/".*/, "", value); print value; count++
        }
        END { if (count != 1) exit 1 }
    ' Cargo.toml)
    if [[ "$current" != "$client" || "$current" != "$dependency" ]]; then
        echo 'Crate versions and the API client dependency must match' >&2
        exit 1
    fi
    validate_version "$current"
    echo "$current"
}

update_versions() {
    local current="$1" new="$2" manifest tmp
    for manifest in Cargo.toml crates/braintrust-api-client/Cargo.toml; do
        tmp=$(mktemp "${manifest}.XXXXXX")
        awk -v old="$current" -v new="$new" '
            /^\[/ { in_package = ($0 == "[package]") }
            in_package && $0 == "version = \"" old "\"" { $0 = "version = \"" new "\"" }
            $0 == "braintrust-api-client = { version = \"=" old "\", path = \"crates/braintrust-api-client\" }" {
                $0 = "braintrust-api-client = { version = \"=" new "\", path = \"crates/braintrust-api-client\" }"
            }
            { print }
        ' "$manifest" > "$tmp"
        cat "$tmp" > "$manifest"
        rm "$tmp"
    done
}

require_clean() {
    if [[ -n "$(git status --porcelain)" ]]; then
        echo 'Working tree must be clean' >&2
        exit 1
    fi
}

prepare() {
    local version="$1" current branch body
    validate_version "$version"
    require_clean
    current=$(current_version)
    if [[ "$version" == "$current" ]]; then
        echo "Version is already $version" >&2
        exit 1
    fi
    git fetch origin main --tags
    if git show-ref --verify --quiet "refs/tags/v$version"; then
        echo "Tag v$version already exists" >&2
        exit 1
    fi
    if [[ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]]; then
        echo 'Prepare releases from the current origin/main commit' >&2
        exit 1
    fi
    branch="release/v$version"
    git switch -C "$branch"
    update_versions "$current" "$version"
    [[ "$(current_version)" == "$version" ]]
    git add Cargo.toml crates/braintrust-api-client/Cargo.toml
    git commit -m "chore: release v$version"
    git push --force-with-lease origin "$branch"
    body="Merging this PR releases version $version to crates.io."
    if gh pr view "$branch" --json number >/dev/null 2>&1; then
        gh pr edit "$branch" --title "chore: release v$version" --body "$body"
    else
        gh pr create --base main --head "$branch" --title "chore: release v$version" --body "$body"
    fi
}

publish() {
    local version tag previous status crate tmp remote_tag
    require_clean
    version=$(current_version)
    tag="v$version"
    if [[ ${1-} == --previous ]]; then
        previous=$(git show "$2:Cargo.toml" | package_version)
        if [[ "$version" == "$previous" ]]; then
            echo 'Version unchanged; skipping release'
            return
        fi
    elif [[ ${1-} == --tag && "$2" != "$tag" ]]; then
        echo "Requested tag $2 does not match $tag" >&2
        exit 1
    fi
    git fetch origin main --tags
    if ! git merge-base --is-ancestor HEAD origin/main; then
        echo 'The release commit must be on origin/main' >&2
        exit 1
    fi
    if git show-ref --verify --quiet "refs/tags/$tag"; then
        if [[ "$(git rev-parse "refs/tags/$tag^{commit}")" != "$(git rev-parse HEAD)" ]]; then
            echo "Tag $tag already points to another commit" >&2
            exit 1
        fi
    else
        git tag "$tag"
    fi
    # A matching local tag may remain after an earlier push failed.
    remote_tag=$(git ls-remote --tags origin "refs/tags/$tag" "refs/tags/$tag^{}")
    if [[ -z "$remote_tag" ]]; then
        git push origin "refs/tags/$tag"
    fi

    tmp=$(mktemp)
    trap 'rm -f "$tmp"' RETURN
    for crate in braintrust-api-client braintrust-sdk-rust; do
        status=$(curl --silent --show-error --retry 3 -A 'braintrust-sdk-rust release workflow' -o "$tmp" -w '%{http_code}' "https://crates.io/api/v1/crates/$crate/$version")
        case "$status" in
            200)
                jq -e '.version.yanked == false' "$tmp" > /dev/null || { echo 'Published version is yanked or invalid' >&2; exit 1; }
                echo "$crate $version is already published; skipping"
                ;;
            404) cargo publish --package "$crate" ;;
            *) echo "crates.io returned HTTP $status for $crate $version" >&2; exit 1 ;;
        esac
    done
}

case "${1-}" in
    prepare)
        [[ $# == 2 ]] || { echo 'Usage: scripts/release.sh prepare <version>' >&2; exit 1; }
        prepare "$2"
        ;;
    publish)
        shift
        if [[ $# != 0 && ! ( $# == 2 && ( "$1" == --previous || "$1" == --tag ) ) ]]; then
            echo 'Usage: scripts/release.sh publish [--previous <commit> | --tag <tag>]' >&2
            exit 1
        fi
        publish "$@"
        ;;
    *) echo 'Usage: scripts/release.sh {prepare <version>|publish [--previous <commit> | --tag <tag>]}' >&2; exit 1 ;;
esac
