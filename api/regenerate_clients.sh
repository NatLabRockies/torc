#!/bin/bash
set -euo pipefail

# Pin both version (for readability) and digest (for reproducibility).
# To update: docker pull openapitools/openapi-generator-cli:NEW_VERSION
#            docker inspect --format='{{index .RepoDigests 0}}' openapitools/openapi-generator-cli:NEW_VERSION
OPENAPI_CLI_VERSION="${OPENAPI_CLI_VERSION:-v7.16.0}"
OPENAPI_CLI_DIGEST="sha256:e56372add5e038753fb91aa1bbb470724ef58382fdfc35082bf1b3e079ce353c"
CONTAINER_EXEC="${CONTAINER_EXEC:-docker}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
SPEC_PATH="${SCRIPT_DIR}/openapi.yaml"
API_VERSION="$(
  awk -F'"' '/pub const HTTP_API_VERSION:/ { print $2; exit }' "${REPO_ROOT}/src/api_version.rs"
)"

TMP_PYTHON_CLIENT="${TMP_PYTHON_CLIENT:-${SCRIPT_DIR}/python_client}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --spec)
      if [[ $# -lt 2 ]]; then
        echo "--spec requires a path" >&2
        exit 1
      fi
      SPEC_PATH="$2"
      shift 2
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

if [[ ! -f "${SPEC_PATH}" ]]; then
  echo "OpenAPI spec not found: ${SPEC_PATH}" >&2
  exit 1
fi

if [[ -z "${API_VERSION}" ]]; then
  echo "Failed to read HTTP API version from src/api_version.rs" >&2
  exit 1
fi

SPEC_PATH="$(cd "$(dirname "${SPEC_PATH}")" && pwd)/$(basename "${SPEC_PATH}")"
SPEC_DIR="$(dirname "${SPEC_PATH}")"
SPEC_FILE="$(basename "${SPEC_PATH}")"

docker_run() {
  case "${OSTYPE:-}" in
    msys*|cygwin*)
      MSYS_NO_PATHCONV=1 "${CONTAINER_EXEC}" "$@"
      ;;
    *)
      "${CONTAINER_EXEC}" "$@"
      ;;
  esac
}

rm -rf "${TMP_PYTHON_CLIENT}"
mkdir -p "${TMP_PYTHON_CLIENT}"

bash "${SCRIPT_DIR}/regenerate_rust_client.sh" --spec "${SPEC_PATH}"

docker_run run \
  -v "${SCRIPT_DIR}":/data \
  -v "${SPEC_DIR}":/spec \
  -v "${TMP_PYTHON_CLIENT}":/python_client \
  "docker.io/openapitools/openapi-generator-cli:${OPENAPI_CLI_VERSION}@${OPENAPI_CLI_DIGEST}" \
  generate -g python --input-spec="/spec/${SPEC_FILE}" -o /python_client -c /data/config.json \
  --openapi-normalizer=SIMPLIFY_ONEOF_ANYOF=true \
  --additional-properties=packageVersion="${API_VERSION}"

rm -rf "${REPO_ROOT}/python_client/src/torc/openapi_client"/*
cp -r "${TMP_PYTHON_CLIENT}/torc/openapi_client/"* "${REPO_ROOT}/python_client/src/torc/openapi_client/"
rm -rf "${TMP_PYTHON_CLIENT}"
