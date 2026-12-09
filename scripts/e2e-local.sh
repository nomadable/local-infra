#!/usr/bin/env bash
# End-to-end smoke test against a private rootless Docker daemon.
#
# Exercises the PRD §15 release criteria that do not need a VPS: engine
# creation, two isolated project databases on one engine, cross-account
# isolation, restart persistence, backup/restore, single-resource deletion,
# the MinIO equivalents, and read-only discovery of foreign containers.
#
# Requires Linux, Docker, dockerd-rootless.sh and a working rootless Docker
# setup. The daemon, its socket, and its data are private to this run; the
# user's Docker daemon is never used. Failed runs retain their state.
#
#   scripts/e2e-local.sh            # build, run, clean up on success
#   KEEP=1 scripts/e2e-local.sh     # leave the private daemon for inspection
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

USER_ID="$(id -u)" || exit 1
USER_NAME="$(id -un)" || exit 1
if [ "$(uname -s)" != "Linux" ] || [ "$USER_ID" = "0" ]; then
  echo "E2E requires an unprivileged Linux user and a private rootless Docker daemon" >&2
  exit 2
fi
unset -f docker 2>/dev/null || :
for command in docker dockerd-rootless.sh python3 timeout; do
  if ! command -v "$command" >/dev/null 2>&1; then
    printf 'E2E requires %s\n' "$command" >&2
    exit 2
  fi
done

LINF_STATE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/linf-e2e.XXXXXX")" || exit 1
LINF_STATE_DIR="$(cd "$LINF_STATE_DIR" && pwd -P)" || exit 1
export LINF_STATE_DIR
BACKUPS="$LINF_STATE_DIR/backups"
BIN="$ROOT/target/debug/linf"
RUN_ID="${LINF_STATE_DIR##*/}"

PASS=0
FAIL=0
CURRENT=""
PRESERVE_STATE=0
DAEMON_STARTED=0
DAEMON_ID=""
DAEMON_PID=""
GUARD_PID=""
GUARD_IN=""
GUARD_OUT=""
FOREIGN_ID=""
TARGET_ID=""

say()  { printf '\n\033[1m== %s\033[0m\n' "$*"; }
ok()   { PASS=$((PASS + 1)); printf '  \033[32mok\033[0m   %s\n' "$*"; }
bad()  {
  FAIL=$((FAIL + 1))
  PRESERVE_STATE=1
  printf '  \033[31mFAIL\033[0m %s\n' "$*" >&2
  exit 1
}

# check <description> <expected-exit> <command...>
check() {
  local desc="$1" want="$2"; shift 2
  local out rc
  require_daemon
  out="$("$@" 2>&1)"; rc=$?
  require_daemon
  if [ "$rc" -eq "$want" ]; then
    ok "$desc"
  else
    printf '%s\n' "$out" | sed 's/^/       /'
    bad "$desc (exit $rc, expected $want)"
  fi
  CURRENT="$out"
}

# contains <description> <needle>  — asserts against the last check's output
contains() {
  if printf '%s' "$CURRENT" | grep -qF -- "$2"; then
    ok "$1"
  else
    printf '%s\n' "$CURRENT" | sed 's/^/       /'
    bad "$1 (output did not contain '$2')"
  fi
}

# Published host port the app actually chose for an engine kind (ENG-007 may
# have substituted it).
engine_port() {
  "$BIN" engine list --json | python3 -c '
import json, sys
kind = sys.argv[1]
for row in json.load(sys.stdin):
    engine = row["engine"]
    if engine["engine"] == kind:
        print(engine["host_port"])
        break
' "$1"
}

docker_healthy() {
  local current
  [ -n "$DAEMON_ID" ] || return 1
  current="$(timeout 5 docker --host "$DOCKER_HOST" info --format '{{.ID}}|{{.DockerRootDir}}' 2>/dev/null)" || return 1
  [ "$current" = "$DAEMON_ID|$LINF_STATE_DIR/docker-data" ]
}

require_daemon() {
  if ! docker_healthy; then
    bad "private Docker daemon unavailable or changed; refusing further operations"
  fi
}

# A successful listing proves absence; a failed inspect does not.
resource_absent() {
  local kind="$1" expected="$2" names name
  case "$kind" in
    container) names="$(docker container ls --all --format '{{.Names}}')" || return 2 ;;
    volume) names="$(docker volume ls --format '{{.Name}}')" || return 2 ;;
    *) return 2 ;;
  esac
  while IFS= read -r name; do
    [ "$name" = "$expected" ] && return 1
  done <<< "$names"
  return 0
}

# Record both the immutable container ID and the volume's creation identity,
# and require the target UUID generated in this run on both resources.
engine_identity() {
  local container="$1" volume="$2" container_info volume_info
  local id managed owner volume_name created
  container_info="$(docker container inspect --format \
    '{{.Id}}|{{index .Config.Labels "local-infra.managed"}}|{{index .Config.Labels "local-infra.target-id"}}' \
    "$container")" || return 1
  IFS='|' read -r id managed owner <<< "$container_info"
  [[ "$id" =~ ^[0-9a-f]{64}$ ]] && [ "$managed" = "true" ] && [ "$owner" = "$TARGET_ID" ] || return 1
  volume_info="$(docker volume inspect --format \
    '{{.Name}}|{{index .Labels "local-infra.managed"}}|{{index .Labels "local-infra.target-id"}}|{{.CreatedAt}}' \
    "$volume")" || return 1
  IFS='|' read -r volume_name managed owner created <<< "$volume_info"
  [ "$volume_name" = "$volume" ] && [ "$managed" = "true" ] && \
    [ "$owner" = "$TARGET_ID" ] && [ -n "$created" ] || return 1
  printf '%s\n%s\n' "$container_info" "$volume_info"
}

require_engine_identity() {
  local expected="$1" current
  require_daemon
  current="$(engine_identity "$2" "$3")" || bad "could not verify ownership of $2 and $3"
  [ "$current" = "$expected" ] || bad "ownership or identity of $2 and $3 changed"
  require_daemon
}

cleanup() {
  local rc=$? preserve="$PRESERVE_STATE" observed containers volumes
  trap - EXIT
  trap '' INT TERM PIPE

  if [ "${KEEP:-0}" = "1" ]; then
    if [ -n "$GUARD_IN" ]; then
      printf 'keep\n' >&"$GUARD_IN" 2>/dev/null || rc=1
    fi
    if [ -n "$GUARD_PID" ]; then wait "$GUARD_PID" || rc=1; fi
    printf '\nKEEP=1: state in %s, Docker host %s, daemon PID %s\n' \
      "$LINF_STATE_DIR" "${DOCKER_HOST:-unavailable}" "${DAEMON_PID:-unavailable}"
    exit "$rc"
  fi

  if [ "$DAEMON_STARTED" -eq 1 ] && [ "$rc" -ne 0 ]; then preserve=1; fi
  if [ "$DAEMON_STARTED" -eq 1 ] && [ "$preserve" -eq 0 ]; then
    if ! docker_healthy; then
      preserve=1
    elif [ -z "$FOREIGN_ID" ]; then
      preserve=1
    elif ! observed="$(docker container inspect --format \
      '{{.Id}}|{{index .Config.Labels "local-infra.e2e-run"}}' "$FOREIGN_ID")" || \
      [ "$observed" != "$FOREIGN_ID|$RUN_ID" ]; then
      preserve=1
    elif ! docker rm --force --volumes "$FOREIGN_ID" >/dev/null; then
      preserve=1
    elif ! docker_healthy; then
      preserve=1
    elif ! containers="$(docker container ls --all --quiet --no-trunc)" || \
      ! volumes="$(docker volume ls --quiet)"; then
      preserve=1
    elif [ -n "$containers" ] || [ -n "$volumes" ]; then
      preserve=1
    fi
  fi

  # The supervisor owns the daemon process and stops it even if this shell
  # disappears. A failed stop preserves the data instead of deleting it.
  if [ -n "$GUARD_IN" ]; then
    printf 'stop\n' >&"$GUARD_IN" 2>/dev/null || preserve=1
  fi
  if [ -n "$GUARD_PID" ]; then wait "$GUARD_PID" || preserve=1; fi

  if [ "$preserve" -eq 0 ]; then
    rm -rf -- "$LINF_STATE_DIR" || rc=1
  else
    printf '\nDocker cleanup not verified; preserving private state in %s\n' "$LINF_STATE_DIR" >&2
    rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

say "build"
cargo build --quiet || { echo "build failed"; exit 1; }
[ -x "$BIN" ] || { echo "missing $BIN"; exit 1; }

# Never use an inherited Docker context or client configuration. The daemon
# starts with its own runtime, configuration, PID file and data root.
export XDG_RUNTIME_DIR="$LINF_STATE_DIR/runtime"
export XDG_CONFIG_HOME="$LINF_STATE_DIR/config"
export XDG_DATA_HOME="$LINF_STATE_DIR/data"
export DOCKER_CONFIG="$LINF_STATE_DIR/docker-client"
export DOCKER_HOST="unix://$XDG_RUNTIME_DIR/docker.sock"
unset DOCKER_CONTEXT DOCKER_TLS DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_API_VERSION
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" \
  "$DOCKER_CONFIG" "$LINF_STATE_DIR/home" "$LINF_STATE_DIR/tmp" || exit 1
export TMPDIR="$LINF_STATE_DIR/tmp"
chmod 700 "$XDG_RUNTIME_DIR" || exit 1
printf '{}\n' > "$LINF_STATE_DIR/daemon.json" || exit 1

# The supervisor keeps the daemon as its child. EOF also stops it, so an
# interrupted shell cannot leave an untracked daemon using the private state.
coproc DOCKER_GUARD {
  python3 -c '
import subprocess, sys
with open(sys.argv[1], "a") as log:
    try:
        daemon = subprocess.Popen(sys.argv[2:], stdin=subprocess.DEVNULL, stdout=log,
                                  stderr=subprocess.STDOUT, start_new_session=True)
    except OSError as error:
        print("cannot start private Docker daemon: " + str(error), file=sys.stderr)
        sys.exit(1)
    keep = False
    try:
        print(daemon.pid, flush=True)
        keep = sys.stdin.readline().strip() == "keep"
    finally:
        if not keep:
            if daemon.poll() is None:
                try:
                    daemon.terminate()
                except ProcessLookupError:
                    pass
            try:
                daemon.wait(timeout=30)
            except subprocess.TimeoutExpired:
                print("private Docker daemon did not stop", file=sys.stderr)
                sys.exit(1)
' "$LINF_STATE_DIR/docker.log" env -i \
    "PATH=$PATH" "HOME=$LINF_STATE_DIR/home" "USER=$USER_NAME" \
    "TMPDIR=$LINF_STATE_DIR/tmp" "XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR" \
    "XDG_CONFIG_HOME=$XDG_CONFIG_HOME" "XDG_DATA_HOME=$XDG_DATA_HOME" \
    "DOCKERD_ROOTLESS_ROOTLESSKIT_STATE_DIR=$LINF_STATE_DIR/rootlesskit" \
    dockerd-rootless.sh --host="$DOCKER_HOST" \
    --data-root="$LINF_STATE_DIR/docker-data" --exec-root="$LINF_STATE_DIR/docker-exec" \
    --pidfile="$LINF_STATE_DIR/dockerd.pid" --config-file="$LINF_STATE_DIR/daemon.json"
}
DAEMON_STARTED=1
GUARD_PID="${DOCKER_GUARD_PID:-}"
GUARD_IN="${DOCKER_GUARD[1]:-}"
GUARD_OUT="${DOCKER_GUARD[0]:-}"
if [ -z "$GUARD_PID" ] || [ -z "$GUARD_IN" ] || [ -z "$GUARD_OUT" ] || \
  ! IFS= read -r DAEMON_PID <&"$GUARD_OUT"; then
  echo "could not start private Docker daemon supervisor" >&2
  exit 1
fi
for ((attempt = 0; attempt < 60; attempt++)); do
  if daemon_info="$(timeout 5 docker --host "$DOCKER_HOST" info --format '{{.ID}}|{{.DockerRootDir}}' 2>/dev/null)"; then
    DAEMON_ID="${daemon_info%%|*}"
    daemon_root="${daemon_info#*|}"
    if [[ "$DAEMON_ID" =~ ^[A-Za-z0-9:]+$ ]] && [ "$daemon_root" = "$LINF_STATE_DIR/docker-data" ]; then
      break
    fi
  fi
  DAEMON_ID=""
  kill -0 "$GUARD_PID" 2>/dev/null || break
  sleep 1
done
if [ -z "$DAEMON_ID" ]; then
  printf 'private Docker daemon unavailable; see %s/docker.log\n' "$LINF_STATE_DIR" >&2
  exit 1
fi
require_daemon
containers="$(docker container ls --all --quiet --no-trunc)" || bad "could not inspect private containers"
volumes="$(docker volume ls --quiet)" || bad "could not inspect private volumes"
[ -z "$containers" ] && [ -z "$volumes" ] || bad "private Docker daemon is not empty"
require_daemon

say "doctor and target registration"
check "doctor runs"                       0 "$BIN" doctor
check "local target registers"            0 "$BIN" target add-local --name local
check "target list shows it connected"    0 "$BIN" target list
contains "docker reported reachable" "connected"
check "duplicate target name refused"     2 "$BIN" target add-local --name local
check "target identity is available"      0 "$BIN" target list --json
TARGET_ID="$(printf '%s' "$CURRENT" | python3 -c '
import json, sys, uuid
rows = json.load(sys.stdin)
if len(rows) != 1:
    raise ValueError("expected exactly one private target")
target_id = rows[0]["target"]["id"]
uuid.UUID(target_id)
print(target_id)
')" || bad "could not read the private target identity"
[ -n "$TARGET_ID" ] || bad "private target identity is empty"

say "postgres engine"
check "engine plan is preview only"       0 "$BIN" engine ensure local postgres 17 --plan
contains "plan marks the container new" "신규"
check "no container created by --plan"    0 resource_absent container linf-postgres-17
check "engine ensure creates it"          0 "$BIN" engine ensure local postgres 17
check "container now exists"              0 docker inspect --type container linf-postgres-17
require_daemon
PG_IDENTITY="$(engine_identity linf-postgres-17 linf-pg17-data)" || bad "could not verify postgres ownership"
PG_CONTAINER_ID="${PG_IDENTITY%%|*}"
require_daemon
check "engine ensure is idempotent"       0 "$BIN" engine ensure local postgres 17
# The engine may substitute the port when something else already publishes the
# default one (ENG-007), so read back what it actually chose.
PG_PORT="$(engine_port postgres)" || bad "could not read postgres port"
[ -n "$PG_PORT" ] || bad "postgres port is missing"
require_daemon
check "port bound to loopback only"       0 docker port linf-postgres-17 5432
contains "loopback binding" "127.0.0.1:${PG_PORT}"
check "managed label present"             0 docker inspect -f '{{index .Config.Labels "local-infra.managed"}}' linf-postgres-17
contains "label is true" "true"

say "two project databases on one engine"
check "first database"                    0 "$BIN" db create --target local --project Letsbid
check "second database"                   0 "$BIN" db create --target local --project Tamche
check "listing shows both"                0 "$BIN" db list
contains "letsbid listed" "letsbid_dev"
contains "tamche listed" "tamche_dev"
check "only one engine container"         0 bash -o pipefail -c 'test "$(docker ps -q --filter name=linf-postgres-17 | wc -l | tr -d " ")" = 1'
check "duplicate database refused"        2 "$BIN" db create --target local --project Letsbid
check "connection test passes"            0 "$BIN" db test letsbid_dev
check "url is printable"                  0 "$BIN" db url letsbid_dev
contains "url points at the engine" "@127.0.0.1:${PG_PORT}/letsbid_dev"
check "env block is printable"            0 "$BIN" db env letsbid_dev
contains "env has DATABASE_URL" "DATABASE_URL=postgresql://"

say "cross-project isolation"
LETSBID_PW="$("$BIN" db env letsbid_dev | sed -n 's/^PGPASSWORD=//p')" || bad "could not read database credentials"
[ -n "$LETSBID_PW" ] || bad "database credentials are missing"
export PGPASSWORD="$LETSBID_PW"
check "postgres hostname"                 0 docker exec "$PG_CONTAINER_ID" hostname
PG_HOSTNAME="$CURRENT"
[ -n "$PG_HOSTNAME" ] || bad "postgres hostname is missing"
check "letsbid_user reaches its own database" 0 \
  docker exec -e PGPASSWORD "$PG_CONTAINER_ID" \
  psql -h "$PG_HOSTNAME" -U letsbid_user -d letsbid_dev -c 'select 1'
check "letsbid_user cannot reach tamche_dev" 2 \
  docker exec -e PGPASSWORD "$PG_CONTAINER_ID" \
  psql -h "$PG_HOSTNAME" -U letsbid_user -d tamche_dev -c 'select 1'
unset PGPASSWORD LETSBID_PW

say "durability across restart"
check "create smoke table"                0 docker exec "$PG_CONTAINER_ID" psql -U linf_admin -d letsbid_dev \
  -c 'create table if not exists smoke(id int primary key)'
check "seed smoke table"                  0 docker exec "$PG_CONTAINER_ID" psql -U linf_admin -d letsbid_dev \
  -c 'insert into smoke values (1) on conflict do nothing'
require_engine_identity "$PG_IDENTITY" linf-postgres-17 linf-pg17-data
check "engine restarts"                   0 "$BIN" engine restart local postgres 17
sleep 3
check "row survived the restart"          0 bash -o pipefail -c \
  'docker exec linf-postgres-17 psql -U linf_admin -d letsbid_dev -tAc "select count(*) from smoke" | grep -q "^1$"'

say "backup and restore"
mkdir -p "$BACKUPS"
check "backup runs"                       0 "$BIN" backup run letsbid_dev --out "$BACKUPS"
check "backup is recorded"                0 "$BIN" backup list letsbid_dev
contains "backup marked ok" "ok"
BACKUP_FILE="$(ls -1 "$BACKUPS"/letsbid_dev-*.dump 2>/dev/null | head -1)"
if [ -n "$BACKUP_FILE" ]; then ok "dump file exists"; else bad "dump file exists"; fi
check "restore target database"           0 "$BIN" db create --target local --project Restored
check "restore into it"                   0 "$BIN" backup restore "$BACKUP_FILE" --into restored_dev --yes
check "restored data is present"          0 bash -o pipefail -c \
  'docker exec linf-postgres-17 psql -U linf_admin -d restored_dev -tAc "select count(*) from smoke" | grep -q "^1$"'

say "single-resource deletion"
require_engine_identity "$PG_IDENTITY" linf-postgres-17 linf-pg17-data
check "drop needs confirmation"           2 "$BIN" db drop tamche_dev
check "drop with --yes"                   0 "$BIN" db drop tamche_dev --yes
check "tamche is gone"                    0 bash -o pipefail -c \
  'databases="$(docker exec linf-postgres-17 psql -U linf_admin -lqt)" || exit 1; ! printf "%s\n" "$databases" | cut -d"|" -f1 | grep -qw tamche_dev'
check "letsbid survived"                  0 "$BIN" db test letsbid_dev
check "engine still running"              0 bash -c \
  'test "$(docker inspect -f "{{.State.Running}}" linf-postgres-17)" = true'

say "minio engine and buckets"
check "minio engine ensure"               0 "$BIN" engine ensure local minio latest
check "minio container exists"            0 docker inspect --type container linf-minio-latest
require_daemon
MINIO_IDENTITY="$(engine_identity linf-minio-latest linf-minio-latest-data)" || bad "could not verify minio ownership"
require_daemon
S3_PORT="$(engine_port minio)" || bad "could not read minio port"
[ -n "$S3_PORT" ] || bad "minio port is missing"
require_daemon
check "s3 port on loopback"               0 docker port linf-minio-latest 9000
contains "s3 loopback binding" "127.0.0.1:${S3_PORT}"
check "console port published"            0 docker port linf-minio-latest 9001
check "bucket create"                     0 "$BIN" bucket create --target local --project Letsbid
check "second bucket create"              0 "$BIN" bucket create --target local --project Tamche
check "bucket list"                       0 "$BIN" bucket list
contains "letsbid bucket listed" "letsbid"
check "bucket access test"                0 "$BIN" bucket test letsbid-dev
check "bucket env block"                  0 "$BIN" bucket env letsbid-dev
contains "env has endpoint" "S3_ENDPOINT=http://127.0.0.1:${S3_PORT}"
contains "env has aws aliases" "AWS_ACCESS_KEY_ID="
check "duplicate bucket refused"          2 "$BIN" bucket create --target local --project Letsbid

say "bucket isolation and backup"
check "bucket backup runs"                0 "$BIN" backup run letsbid-dev --out "$BACKUPS"
BUCKET_ARCHIVE="$(ls -1 "$BACKUPS"/letsbid-dev-*.objects 2>/dev/null | head -1)"
if [ -n "$BUCKET_ARCHIVE" ]; then ok "object archive exists"; else bad "object archive exists"; fi
if [ -n "$BUCKET_ARCHIVE" ]; then
  check "bucket restore"                  0 "$BIN" backup restore "$BUCKET_ARCHIVE" --into letsbid-dev --overwrite --yes
fi
require_engine_identity "$MINIO_IDENTITY" linf-minio-latest linf-minio-latest-data
check "bucket drop with --yes"            0 "$BIN" bucket drop tamche-dev --yes
check "other bucket survived"             0 "$BIN" bucket test letsbid-dev

say "foreign resources are read-only"
check "postgres image is available"       0 docker container inspect --format '{{.Image}}' "$PG_CONTAINER_ID"
PG_IMAGE="$CURRENT"
[[ "$PG_IMAGE" =~ ^sha256:[0-9a-f]{64}$ ]] || bad "could not verify fixture image"
check "unmanaged fixture starts"          0 docker run --detach --network none \
  --name e2e-foreign --label "local-infra.e2e-run=$RUN_ID" \
  --entrypoint /bin/sh "$PG_IMAGE" -c 'while :; do sleep 3600; done'
FOREIGN_ID="$CURRENT"
[[ "$FOREIGN_ID" =~ ^[0-9a-f]{64}$ ]] || bad "could not verify fixture container ID"
check "discovery lists unmanaged containers" 0 "$BIN" discover local
contains "read-only notice shown" "변경하지 않습니다"
contains "an unmanaged container is listed" "e2e-foreign"
check "unmanaged fixture is still running" 0 bash -c \
  'test "$(docker inspect -f "{{.State.Running}}" "$1")" = true' _ "$FOREIGN_ID"

say "json output and exit codes"
check "tunnel status as json"             0 "$BIN" tunnel status --json
check "unknown database is exit 2"        2 "$BIN" db url no_such_db
check "unknown subcommand is exit 2"      2 "$BIN" nonsense
check "json error envelope"               2 "$BIN" db url no_such_db --json
contains "json error is machine readable" '"kind": "not_found"'

say "teardown through the app"
require_engine_identity "$PG_IDENTITY" linf-postgres-17 linf-pg17-data
check "engine remove needs confirmation"  2 "$BIN" engine rm local postgres 17 --volume
require_engine_identity "$PG_IDENTITY" linf-postgres-17 linf-pg17-data
check "engine remove with --yes"          0 "$BIN" engine rm local postgres 17 --volume --yes
check "postgres container gone"           0 resource_absent container linf-postgres-17
check "postgres volume gone"              0 resource_absent volume linf-pg17-data
require_engine_identity "$MINIO_IDENTITY" linf-minio-latest linf-minio-latest-data
check "minio remove"                      0 "$BIN" engine rm local minio latest --volume --yes
check "minio container gone"              0 resource_absent container linf-minio-latest
check "minio volume gone"                 0 resource_absent volume linf-minio-latest-data

printf '\n\033[1m%d passed, %d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
