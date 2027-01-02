#!/usr/bin/env bash
set -euo pipefail

# Builds the corresponding GPLv3 FFmpeg source archive for clipaz Windows builds
# from pinned BtbN/FFmpeg-Builds and FFmpeg commits, filters downloaded library
# sources to the stages enabled for `win64 gpl`, updates `libraries` and
# `source_archive_sha256` in packaging/windows/ffmpeg.json, and writes
# `ffmpeg-<version>-source.tar.gz`.
#
# Requires: docker, git, jq, sha256sum, tar, gzip, xz.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

FFMPEG_JSON="${SCRIPT_DIR}/ffmpeg.json"
OUTPUT_DIR="${REPO_ROOT}/dist"
CACHE_DIR=""
FFMPEG_VERSION=""
FFMPEG_COMMIT=""
BTBN_COMMIT=""
ADDIN=""
UPDATE_JSON=1

usage() {
    cat <<'EOF'
Usage: build-ffmpeg-source-archive.sh [options]

Options:
  --ffmpeg-json <path>    Path to ffmpeg.json (default: packaging/windows/ffmpeg.json)
  --output-dir <path>     Directory to write ffmpeg-<version>-source.tar.gz (default: dist)
  --cache-dir <path>      Optional persistent directory for BtbN .cache/downloads (resumable)
  --version <ver>         Override FFmpeg version string (default: from ffmpeg.json)
  --ffmpeg-commit <sha>   Override FFmpeg git commit SHA (default: from ffmpeg.json)
  --btbn-commit <sha>     Override BtbN/FFmpeg-Builds commit SHA (default: from ffmpeg.json)
  --addin <name>          BtbN release branch addin (e.g. 8.1); auto-detected from version if omitted
  --no-update-json        Do not update libraries / source_archive_sha256 in ffmpeg.json
  -h, --help              Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --ffmpeg-json)
            FFMPEG_JSON="$2"
            shift 2
            ;;
        --output-dir)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --cache-dir)
            CACHE_DIR="$2"
            shift 2
            ;;
        --version)
            FFMPEG_VERSION="$2"
            shift 2
            ;;
        --ffmpeg-commit)
            FFMPEG_COMMIT="$2"
            shift 2
            ;;
        --btbn-commit)
            BTBN_COMMIT="$2"
            shift 2
            ;;
        --addin)
            ADDIN="$2"
            shift 2
            ;;
        --no-update-json)
            UPDATE_JSON=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

for cmd in docker git jq sha256sum tar xz gzip; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "Error: required tool '$cmd' not found in PATH" >&2
        exit 1
    fi
done

if [[ -f "$FFMPEG_JSON" ]]; then
    [[ -z "$FFMPEG_VERSION" ]] && FFMPEG_VERSION="$(jq -r '.version // empty' "$FFMPEG_JSON")"
    [[ -z "$FFMPEG_COMMIT" ]] && FFMPEG_COMMIT="$(jq -r '.ffmpeg_commit // empty' "$FFMPEG_JSON")"
    [[ -z "$BTBN_COMMIT" ]] && BTBN_COMMIT="$(jq -r '.btbn_commit // empty' "$FFMPEG_JSON")"
fi

if [[ -z "$FFMPEG_VERSION" || -z "$FFMPEG_COMMIT" || -z "$BTBN_COMMIT" ]]; then
    echo "Error: version, ffmpeg_commit, and btbn_commit must be set (via ffmpeg.json or CLI flags)" >&2
    exit 1
fi

ARCHIVE_FILENAME="ffmpeg-${FFMPEG_VERSION}-source.tar.gz"
mkdir -p "$OUTPUT_DIR"
OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
OUTPUT_ARCHIVE="${OUTPUT_DIR}/${ARCHIVE_FILENAME}"

if [[ -n "$CACHE_DIR" ]]; then
    mkdir -p "$CACHE_DIR"
    CACHE_DIR="$(cd "$CACHE_DIR" && pwd)"
    rm -f "${CACHE_DIR}"/*.tmp
fi

WORKDIR="$(mktemp -d)"
trap 'rm -rf -- "$WORKDIR"' EXIT

clone_at_commit() {
    local repo_url="$1"
    local commit="$2"
    local dest="$3"

    git init --quiet "$dest"
    git -C "$dest" remote add origin "$repo_url"
    if ! git -C "$dest" fetch --depth 1 origin "$commit" 2>/dev/null; then
        git -C "$dest" fetch origin
    fi
    git -C "$dest" checkout --quiet --detach "$commit"
    local actual
    actual="$(git -C "$dest" rev-parse HEAD)"
    if [[ "$actual" != "$commit" ]]; then
        echo "Error: checked out commit '$actual' does not match expected '$commit' for $repo_url" >&2
        exit 1
    fi
}

BTBN_DIR="${WORKDIR}/btbn-checkout"
echo "==> Checking out BtbN/FFmpeg-Builds at ${BTBN_COMMIT}"
clone_at_commit "https://github.com/BtbN/FFmpeg-Builds.git" "$BTBN_COMMIT" "$BTBN_DIR"

if [[ -n "$CACHE_DIR" ]]; then
    mkdir -p "${BTBN_DIR}/.cache"
    ln -s "$CACHE_DIR" "${BTBN_DIR}/.cache/downloads"
fi

if [[ -z "$ADDIN" && "$FFMPEG_VERSION" =~ ^n([0-9]+\.[0-9]+) ]]; then
    CANDIDATE_ADDIN="${BASH_REMATCH[1]}"
    if [[ -f "${BTBN_DIR}/addins/${CANDIDATE_ADDIN}.sh" ]]; then
        ADDIN="$CANDIDATE_ADDIN"
    fi
fi

VARS_ARGS=(win64 gpl)
if [[ -n "$ADDIN" ]]; then
    VARS_ARGS+=("$ADDIN")
fi
echo "==> Evaluating enabled BtbN stages for: ${VARS_ARGS[*]}"

echo "==> Running BtbN download.sh (GITHUB_REPOSITORY=BtbN/FFmpeg-Builds)"
(
    cd "$BTBN_DIR"
    GITHUB_REPOSITORY="BtbN/FFmpeg-Builds" ./download.sh
)

STAGE_ROOT="${WORKDIR}/ffmpeg-${FFMPEG_VERSION}-source"
mkdir -p "${STAGE_ROOT}/ffmpeg-builds/.cache/downloads"

echo "==> Filtering downloaded library sources to enabled win64 gpl stages"
LIBRARIES_JSONL="${WORKDIR}/libraries.jsonl"
: > "$LIBRARIES_JSONL"

(
    cd "$BTBN_DIR"
    # shellcheck disable=SC1091
    source util/vars.sh "${VARS_ARGS[@]}"
    FFVER="$(ffbuild_ffver)"

    for SCRIPT in scripts.d/*.sh scripts.d/*/*.sh; do
        PARENT_DIR="$(dirname "$SCRIPT")"
        if [[ "$PARENT_DIR" != "scripts.d" ]]; then
            LAST_SCRIPT="$(ls -1 "${PARENT_DIR}"/*.sh | tail -n 1)"
            if ! (
                # shellcheck disable=SC1091
                source util/dl_functions.sh
                # shellcheck disable=SC1090
                source "$LAST_SCRIPT"
                ffbuild_enabled
            ); then
                continue
            fi
        fi

        META="$(
            SELF="$SCRIPT"
            STAGENAME="$(basename "$SCRIPT" .sh)"
            SCRIPT_REPO=""
            SCRIPT_COMMIT=""
            SCRIPT_REV=""
            SCRIPT_URL=""
            # shellcheck disable=SC1091
            source util/dl_functions.sh
            # shellcheck disable=SC1090
            source "$SCRIPT"
            ffbuild_enabled || exit 0
            STG="$(ffbuild_dockerdl)"
            if [[ -z "$STG" ]]; then
                exit 0
            fi
            DLHASH="$(sha256sum <<<"$STG" | cut -d' ' -f1)"
            LIB_NAME="${STAGENAME#[0-9][0-9]-}"

            # Keep .git intact if the stage invokes git during build (e.g. git am, git tag)
            # or explicitly unshallows history during download.
            KEEP_GIT=0
            if declare -f ffbuild_dockerbuild >/dev/null 2>&1 \
                && declare -f ffbuild_dockerbuild | grep -qE '(^|[^[:alnum:]_])git([^[:alnum:]_]|$)'; then
                KEEP_GIT=1
            fi
            if printf '%s\n' "$STG" | grep -q 'unshallow'; then
                KEEP_GIT=1
            fi

            printf 'STAGE\t%s\t%s\t%s\n' "$STAGENAME" "$DLHASH" "$KEEP_GIT"

            EMITTED=0
            if [[ "$LIB_NAME" == "ffnvcodec" ]]; then
                # Mirror scripts.d/50-ffnvcodec.sh FFVER selection.
                if (( FFVER < 900 )); then
                    SEL_REPO="${SCRIPT_REPO3:-}"
                    SEL_COMMIT="${SCRIPT_COMMIT3:-}"
                elif (( FFVER <= 901 )); then
                    SEL_REPO="${SCRIPT_REPO2:-}"
                    SEL_COMMIT="${SCRIPT_COMMIT2:-}"
                else
                    SEL_REPO="${SCRIPT_REPO:-}"
                    SEL_COMMIT="${SCRIPT_COMMIT:-}"
                fi
                if [[ -z "$SEL_REPO" || -z "$SEL_COMMIT" ]]; then
                    echo "Error: missing ffnvcodec repo/commit for FFVER=${FFVER} in $SCRIPT" >&2
                    exit 1
                fi
                printf 'LIB\t%s\t%s\t%s\n' "$LIB_NAME" "$SEL_REPO" "$SEL_COMMIT"
                EMITTED=1
            else
                LIB_REPO="${SCRIPT_REPO:-${SCRIPT_URL:-}}"
                LIB_COMMIT="${SCRIPT_COMMIT:-${SCRIPT_REV:+r$SCRIPT_REV}}"
                if [[ -n "$LIB_REPO" || -n "$LIB_COMMIT" ]]; then
                    if [[ -z "$LIB_REPO" || -z "$LIB_COMMIT" ]]; then
                        echo "Error: incomplete primary repo/commit in $SCRIPT (repo='$LIB_REPO', commit='$LIB_COMMIT')" >&2
                        exit 1
                    fi
                    printf 'LIB\t%s\t%s\t%s\n' "$LIB_NAME" "$LIB_REPO" "$LIB_COMMIT"
                    EMITTED=1
                fi

                IDX=2
                while true; do
                    REPO_VAR="SCRIPT_REPO${IDX}"
                    URL_VAR="SCRIPT_URL${IDX}"
                    COMMIT_VAR="SCRIPT_COMMIT${IDX}"
                    REV_VAR="SCRIPT_REV${IDX}"
                    SUB_REPO="${!REPO_VAR:-${!URL_VAR:-}}"
                    SUB_REV="${!REV_VAR:-}"
                    SUB_COMMIT="${!COMMIT_VAR:-${SUB_REV:+r$SUB_REV}}"
                    if [[ -z "$SUB_REPO" && -z "$SUB_COMMIT" ]]; then
                        break
                    fi
                    if [[ -z "$SUB_REPO" || -z "$SUB_COMMIT" ]]; then
                        echo "Error: incomplete secondary repo/commit #${IDX} in $SCRIPT" >&2
                        exit 1
                    fi
                    SUB_BASE="$(basename "${SUB_REPO%/}")"
                    SUB_BASE="${SUB_BASE%.git}"
                    SUB_NAME="${SUB_BASE,,}"
                    printf 'LIB\t%s\t%s\t%s\n' "$SUB_NAME" "$SUB_REPO" "$SUB_COMMIT"
                    EMITTED=1
                    IDX=$((IDX + 1))
                done
            fi

            if [[ "$EMITTED" -eq 0 ]]; then
                echo "Error: enabled stage '$SCRIPT' has download commands but no SCRIPT_REPO/SCRIPT_COMMIT metadata" >&2
                exit 1
            fi
        )"

        if [[ -z "$META" ]]; then
            continue
        fi

        while IFS=$'\t' read -r KIND F1 F2 F3; do
            if [[ "$KIND" == "STAGE" ]]; then
                STAGENAME="$F1"
                DLHASH="$F2"
                KEEP_GIT="$F3"
                SRC_TARBALL="${BTBN_DIR}/.cache/downloads/${STAGENAME}_${DLHASH}.tar.xz"
                if [[ ! -f "$SRC_TARBALL" ]]; then
                    echo "Error: expected downloaded source tarball missing: $SRC_TARBALL" >&2
                    exit 1
                fi

                STAGED_TARBALL="${STAGE_ROOT}/ffmpeg-builds/.cache/downloads/${STAGENAME}_${DLHASH}.tar.xz"
                if [[ "$KEEP_GIT" -eq 1 ]]; then
                    echo "    Keeping .git intact for ${STAGENAME}"
                    cp -p "$SRC_TARBALL" "$STAGED_TARBALL"
                else
                    REPACK_DIR="${WORKDIR}/repack-${STAGENAME}"
                    mkdir -p "$REPACK_DIR"
                    tar -xJf "$SRC_TARBALL" -C "$REPACK_DIR" --exclude='.git' --exclude='./.git' --exclude='*/.git'
                    tar -C "$REPACK_DIR" -I "xz -T0 -3" -cf "$STAGED_TARBALL" .
                    rm -rf -- "$REPACK_DIR"
                fi
                ln -sf "${STAGENAME}_${DLHASH}.tar.xz" "${STAGE_ROOT}/ffmpeg-builds/.cache/downloads/${STAGENAME}.tar.xz"
            elif [[ "$KIND" == "LIB" ]]; then
                jq -nc \
                    --arg name "$F1" \
                    --arg repo "$F2" \
                    --arg commit "$F3" \
                    '{ name: $name, repo: $repo, commit: $commit }' >> "$LIBRARIES_JSONL"
            fi
        done <<<"$META"
    done
)

# Sanity-check GPLv3 filtering invariants: x264 must be present, nonfree fdk-aac must be excluded.
if [[ ! -e "${STAGE_ROOT}/ffmpeg-builds/.cache/downloads/50-x264.tar.xz" ]]; then
    echo "Error: expected 50-x264.tar.xz in filtered win64 gpl sources" >&2
    exit 1
fi
if [[ -e "${STAGE_ROOT}/ffmpeg-builds/.cache/downloads/50-fdk-aac.tar.xz" ]]; then
    echo "Error: nonfree 50-fdk-aac.tar.xz must not be included in win64 gpl sources" >&2
    exit 1
fi

LIBRARIES_JSON="$(jq -s 'unique_by([.repo, .commit]) | sort_by(.name)' "$LIBRARIES_JSONL")"
LIB_COUNT="$(jq 'length' <<<"$LIBRARIES_JSON")"
echo "==> Retained ${LIB_COUNT} enabled win64 gpl library entries"

# Copy BtbN build scripts (excluding .git and unfiltered .cache).
tar -C "$BTBN_DIR" --exclude='./.git' --exclude='./.cache' -cf - . \
    | tar -C "${STAGE_ROOT}/ffmpeg-builds" -xf -

echo "==> Checking out FFmpeg at ${FFMPEG_COMMIT}"
FFMPEG_DIR="${WORKDIR}/ffmpeg-checkout"
clone_at_commit "https://github.com/FFmpeg/FFmpeg.git" "$FFMPEG_COMMIT" "$FFMPEG_DIR"
mkdir -p "${STAGE_ROOT}/ffmpeg"
tar -C "$FFMPEG_DIR" --exclude='./.git' -cf - . \
    | tar -C "${STAGE_ROOT}/ffmpeg" -xf -

jq -n \
    --arg version "$FFMPEG_VERSION" \
    --arg ffmpeg_commit "$FFMPEG_COMMIT" \
    --arg btbn_commit "$BTBN_COMMIT" \
    --arg target "win64" \
    --arg variant "gpl" \
    --arg addin "$ADDIN" \
    --argjson libraries "$LIBRARIES_JSON" \
    '{
        version: $version,
        ffmpeg_commit: $ffmpeg_commit,
        btbn_commit: $btbn_commit,
        target: $target,
        variant: $variant,
        addin: $addin,
        license: "GPL-3.0",
        libraries: $libraries
    }' > "${STAGE_ROOT}/SOURCE-MANIFEST.json"

echo "==> Packaging ${OUTPUT_ARCHIVE}"
tar -C "$WORKDIR" -czf "$OUTPUT_ARCHIVE" "ffmpeg-${FFMPEG_VERSION}-source"

ARCHIVE_SHA256="$(sha256sum "$OUTPUT_ARCHIVE" | awk '{print tolower($1)}')"
echo "==> Built ${OUTPUT_ARCHIVE}"
echo "    SHA-256: ${ARCHIVE_SHA256}"

if [[ "$UPDATE_JSON" -eq 1 && -f "$FFMPEG_JSON" ]]; then
    TMP_JSON="${FFMPEG_JSON}.tmp"
    jq \
        --arg version "$FFMPEG_VERSION" \
        --arg ffmpeg_commit "$FFMPEG_COMMIT" \
        --arg btbn_commit "$BTBN_COMMIT" \
        --arg source_archive_filename "$ARCHIVE_FILENAME" \
        --arg source_archive_sha256 "$ARCHIVE_SHA256" \
        --argjson libraries "$LIBRARIES_JSON" \
        '.version = $version
        | .ffmpeg_commit = $ffmpeg_commit
        | .btbn_commit = $btbn_commit
        | .source_archive_filename = $source_archive_filename
        | .source_archive_sha256 = $source_archive_sha256
        | .libraries = $libraries' \
        "$FFMPEG_JSON" > "$TMP_JSON"
    mv "$TMP_JSON" "$FFMPEG_JSON"
    echo "==> Updated ${FFMPEG_JSON} with ${LIB_COUNT} libraries and source_archive_sha256"
    echo "WARNING: url, sha256, and source_archive_url in ${FFMPEG_JSON} were NOT modified." >&2
    echo "         Verify they point to the permanent mirror release assets matching version '${FFMPEG_VERSION}'." >&2
fi
