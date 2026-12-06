#!/usr/bin/env bash
# Builds pgvector into the Postgres that `pg_config` names (mise's, for dev/with-db.sh), so the tests of semantic
# search run against it. CI runs it before `mise run check` and sets SLOPPOD_TEST_PGVECTOR=1, which makes those tests
# fail rather than skip when the extension is missing. Needs a C compiler and make.
set -euo pipefail

PGVECTOR_VERSION=v0.8.7

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
git clone --quiet --depth 1 --branch "$PGVECTOR_VERSION" https://github.com/pgvector/pgvector "$dir/pgvector"
make -C "$dir/pgvector" --quiet PG_CONFIG="$(command -v pg_config)" OPTFLAGS="" >/dev/null
make -C "$dir/pgvector" --quiet PG_CONFIG="$(command -v pg_config)" install >/dev/null
echo "pgvector $PGVECTOR_VERSION installed into $(pg_config --sharedir)"
