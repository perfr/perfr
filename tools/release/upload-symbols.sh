#!/bin/sh
# Copyright (c) 2026 The perfr Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Upload symbol-store directories to the Perfr R2/S3 bucket.
#
# The mirror is optional. Skip only if no destination is configured.
# A partial configuration fails independently of the published archives.
# Use --check-config to validate the settings without transferring files.
#
#   PERFR_SYMBOL_STORE_BUCKET            bucket name (required to upload)
#   PERFR_SYMBOL_STORE_ACCESS_KEY_ID     or AWS_ACCESS_KEY_ID
#   PERFR_SYMBOL_STORE_SECRET_ACCESS_KEY or AWS_SECRET_ACCESS_KEY
#   PERFR_SYMBOL_STORE_ENDPOINT          R2: https://<account>.r2.cloudflarestorage.com
#   PERFR_SYMBOL_STORE_REGION            default: auto
#   PERFR_SYMBOL_STORE_PREFIX            key prefix inside the bucket
#
# Arguments are directories in the symbol-store layout (buildid/... and
# <name>/<GUIDAGE>/...). They are synced as-is, so build-ids from Linux and
# SymSrv keys from Windows land next to each other.

set -eu

bucket="${PERFR_SYMBOL_STORE_BUCKET:-}"
key="${PERFR_SYMBOL_STORE_ACCESS_KEY_ID:-${AWS_ACCESS_KEY_ID:-}}"
secret="${PERFR_SYMBOL_STORE_SECRET_ACCESS_KEY:-${AWS_SECRET_ACCESS_KEY:-}}"

if [ -z "$bucket${PERFR_SYMBOL_STORE_ENDPOINT:-}${PERFR_SYMBOL_STORE_PREFIX:-}${PERFR_SYMBOL_STORE_REGION:-}${PERFR_SYMBOL_STORE_ACCESS_KEY_ID:-}${PERFR_SYMBOL_STORE_SECRET_ACCESS_KEY:-}" ]; then
    message="Symbol mirror disabled. The three symstore archives are available on the GitHub release."
    echo "$message"
    if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
        echo "$message" >>"$GITHUB_STEP_SUMMARY"
    fi
    exit 0
fi

if [ -z "$bucket" ] || [ -z "$key" ] || [ -z "$secret" ]; then
    echo "Incomplete symbol mirror configuration. Set the bucket, access key ID and secret access key." >&2
    exit 2
fi
if ! command -v aws >/dev/null 2>&1; then
    echo "The configured symbol mirror requires the AWS CLI." >&2
    exit 2
fi
if [ "${1:-}" = "--check-config" ]; then
    if [ -n "${GITHUB_OUTPUT:-}" ]; then
        echo "enabled=true" >>"$GITHUB_OUTPUT"
    fi
    exit 0
fi
if [ "$#" -lt 1 ]; then
    echo "symbol store upload: no directories were passed" >&2
    exit 2
fi

export AWS_ACCESS_KEY_ID="$key"
export AWS_SECRET_ACCESS_KEY="$secret"
export AWS_DEFAULT_REGION="${PERFR_SYMBOL_STORE_REGION:-auto}"

prefix="${PERFR_SYMBOL_STORE_PREFIX:-}"
prefix="${prefix#/}"
prefix="${prefix%/}"
dest="s3://${bucket}"
if [ -n "$prefix" ]; then
    dest="${dest}/${prefix}"
fi

for dir do
    if [ ! -d "$dir" ]; then
        echo "symbol store upload: $dir is not a directory" >&2
        exit 2
    fi
    if [ -n "${PERFR_SYMBOL_STORE_ENDPOINT:-}" ]; then
        aws s3 sync "$dir" "$dest" --endpoint-url "$PERFR_SYMBOL_STORE_ENDPOINT" --only-show-errors
    else
        aws s3 sync "$dir" "$dest" --only-show-errors
    fi
done

echo "Symbol store upload complete."
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    echo "Synced $# symbol trees to the configured mirror." >>"$GITHUB_STEP_SUMMARY"
fi
