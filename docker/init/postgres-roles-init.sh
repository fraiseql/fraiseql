#!/bin/bash
# Create the canonical Compose stack's roles, as the database's superuser.
#
# The postgres image creates POSTGRES_USER as the database's superuser. The engine does
# not log in as it: a server with `[control.database]` refuses to boot on an engine
# that is a superuser (docs/operations/control-database.md). This script creates the
# engine's role, `ENGINE_ROLE`, as an ordinary role that owns the database, so the
# schema it serves can be created as it and belongs to it.
#
# Then, when their passwords are set, first-party auth's role and the control role. Each
# is a role of its own that logs in, connects to and creates in the database, and is
# neither a superuser nor exempt from row-level security; docker/init/postgres-auth-role-init.sh
# creates both, so that rule is stated once.
#
# Idempotent: a role that exists keeps its attributes and gets only its password set, so
# it runs on every `docker compose up`, against a volume that already holds the roles.
#
# Run by the `roles` service of the canonical `docker-compose.yml`, against the
# `postgres` service (PGHOST and PGPASSWORD set).
set -euo pipefail

: "${ENGINE_ROLE:?ENGINE_ROLE names the role the engine logs in as}"
: "${ENGINE_PASSWORD:?ENGINE_PASSWORD is the password of the engine role}"

# CREATE ROLE's defaults are the ones the engine needs: not a superuser, not exempt from
# row-level security, no CREATEROLE, no CREATEDB.
psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
    -v engine="$ENGINE_ROLE" -v engine_password="$ENGINE_PASSWORD" -v db="$POSTGRES_DB" <<-'EOSQL'
	SELECT format('CREATE ROLE %I WITH LOGIN', :'engine')
	 WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = :'engine') \gexec
	SELECT format('ALTER ROLE %I PASSWORD %L', :'engine', :'engine_password') \gexec
	SELECT format('ALTER DATABASE %I OWNER TO %I', :'db', :'engine') \gexec
EOSQL
echo "engine role ${ENGINE_ROLE}: present, owner of database ${POSTGRES_DB}"

script="$(dirname "$0")/fraiseql-auth-role-init.sh"
if [ -n "${AUTH_PASSWORD:-}" ]; then
  AUTH_ROLE="$AUTH_ROLE" AUTH_PASSWORD="$AUTH_PASSWORD" bash "$script"
  echo "auth role ${AUTH_ROLE}: present"
else
  echo "AUTH_DB_PASSWORD is not set: no auth role"
fi
if [ -n "${CONTROL_PASSWORD:-}" ]; then
  AUTH_ROLE="$CONTROL_ROLE" AUTH_PASSWORD="$CONTROL_PASSWORD" bash "$script"
  echo "control role ${CONTROL_ROLE}: present"
else
  echo "CONTROL_DB_PASSWORD is not set: no control role"
fi
