#!/usr/bin/env bash
# Tests for the database password file support in deploy/backup/backup.sh and
# restore.sh. They run the real scripts with `sh` (as in the postgres:16-alpine
# image) against fake pg_dump, pg_restore and psql that record the PGPASSWORD
# they are given. No Docker and no Postgres needed.
#   bash deploy/tests/backup_test.sh
# shellcheck disable=SC2016,SC2034,SC2086,SC2164
# (the checks are single-quoted on purpose and eval'd later; $T is a mktemp path)
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BACKUP_SH="$HERE/../backup/backup.sh"
RESTORE_SH="$HERE/../backup/restore.sh"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin"
LOG=$T/calls.log
PW=s3cretdbpw9

cat > "$T/bin/pg_dump" <<'SHIM'
#!/bin/sh
echo "pg_dump PGPASSWORD=[${PGPASSWORD-unset}]" >> "$FAKE_LOG"
for a in "$@"; do case "$a" in --file=*) printf 'fake dump\n' > "${a#--file=}" ;; esac; done
SHIM
cat > "$T/bin/pg_restore" <<'SHIM'
#!/bin/sh
echo "pg_restore PGPASSWORD=[${PGPASSWORD-unset}]" >> "$FAKE_LOG"
SHIM
cat > "$T/bin/psql" <<'SHIM'
#!/bin/sh
echo "psql PGPASSWORD=[${PGPASSWORD-unset}]" >> "$FAKE_LOG"
case "$*" in *tablename*) echo devices ;; *"count("*) echo 7 ;; esac
SHIM
chmod +x "$T/bin/pg_dump" "$T/bin/pg_restore" "$T/bin/psql"

PASS=0; FAILN=0
ok()   { PASS=$((PASS+1)); echo "PASS  $*"; }
bad()  { FAILN=$((FAILN+1)); echo "FAIL  $*"; }
check() { if eval "$1"; then ok "$2"; else bad "$2   [$1]"; fi; }
reset() { rm -rf "$T/backups" "$T/metrics" "$T/pw" "$T/dump.dump"; : > "$LOG"; }
# B script VAR=value...: run a backup once with a clean environment
B() { s=$1; shift
  OUT=$(env -i PATH="$T/bin:/usr/local/bin:/usr/bin:/bin" FAKE_LOG="$LOG" BACKUP_DIR="$T/backups" METRICS_DIR="$T/metrics" \
    BACKUP_RUN_ONCE=1 PGHOST=h PGUSER=u PGDATABASE=d "$@" sh "$s" 2>&1); RC=$?; }
# R script VAR=value...: restore the fake dump into the scratch database
R() { s=$1; shift; printf 'fake dump\n' > "$T/dump.dump"
  OUT=$(env -i PATH="$T/bin:/usr/local/bin:/usr/bin:/bin" FAKE_LOG="$LOG" PGDATABASE=pulsegrid "$@" sh "$s" "$T/dump.dump" 2>&1); RC=$?; }
dumps() { calls=$(grep -c '^pg_dump' "$LOG" || true); echo "$calls"; }

echo "--- B1 backup.sh reads the password from the file"
reset; printf '%s\n' "$PW" > "$T/pw"
B "$BACKUP_SH" PGPASSWORD_FILE="$T/pw"
check '[ $RC -eq 0 ]' "exit 0"
check 'grep -q "^pg_dump PGPASSWORD=\[$PW\]$" "$LOG"' "pg_dump received exactly the password (no newline)"
check 'ls "$T"/backups/pulsegrid-*.dump >/dev/null 2>&1' "a dump was written"
check '! echo "$OUT" | grep -q "$PW"' "the password is not in the output"
reset; printf '%s' "$PW" > "$T/pw"
B "$BACKUP_SH" PGPASSWORD_FILE="$T/pw"
check 'grep -q "^pg_dump PGPASSWORD=\[$PW\]$" "$LOG"' "a file without a trailing newline works too"

echo "--- B2 backup.sh still accepts a plain PGPASSWORD"
reset; B "$BACKUP_SH" PGPASSWORD=plainpw1
check '[ $RC -eq 0 ] && grep -q "^pg_dump PGPASSWORD=\[plainpw1\]$" "$LOG"' "PGPASSWORD alone works as before"
reset; B "$BACKUP_SH"
check '[ $RC -eq 0 ] && grep -q "^pg_dump PGPASSWORD=\[unset\]$" "$LOG"' "no password at all: nothing is invented"

echo "--- B3 backup.sh refuses bad setups before it touches the database"
reset; printf '%s\n' "$PW" > "$T/pw"
B "$BACKUP_SH" PGPASSWORD_FILE="$T/pw" PGPASSWORD=other
check '[ $RC -ne 0 ] && echo "$OUT" | grep -q "not both"' "value and file together: refused"
check '[ "$(dumps)" = 0 ]' "pg_dump was never called"
check '! echo "$OUT" | grep -Eq "$PW|other"' "no password printed"
reset; B "$BACKUP_SH" PGPASSWORD_FILE="$T/does-not-exist"
check '[ $RC -ne 0 ] && echo "$OUT" | grep -q "cannot read PGPASSWORD_FILE"' "missing file: refused, path named"
check '[ "$(dumps)" = 0 ]' "no pg_dump"
reset; : > "$T/pw"
B "$BACKUP_SH" PGPASSWORD_FILE="$T/pw"
check '[ $RC -ne 0 ] && echo "$OUT" | grep -q "is empty"' "empty file: refused"
check '[ "$(dumps)" = 0 ]' "no pg_dump"
reset; mkdir "$T/pw"
B "$BACKUP_SH" PGPASSWORD_FILE="$T/pw"
check '[ $RC -ne 0 ] && echo "$OUT" | grep -q "cannot read PGPASSWORD_FILE"' "a directory (what Docker creates for a missing secret): refused"
check '[ "$(dumps)" = 0 ]' "no pg_dump"
rm -rf "$T/pw"

echo "--- R1 restore.sh reads the password from the file"
reset; printf '%s\n' "$PW" > "$T/pw"
R "$RESTORE_SH" PGPASSWORD_FILE="$T/pw"
check '[ $RC -eq 0 ] && echo "$OUT" | grep -q "restore finished"' "restore ran to the end"
check 'grep -q "^psql PGPASSWORD=\[$PW\]$" "$LOG" && ! grep -q "PGPASSWORD=\[unset\]" "$LOG"' "every psql call received the password"
check '! echo "$OUT" | grep -q "$PW"' "the password is not in the output"
reset; R "$RESTORE_SH" PGPASSWORD=plainpw1
check '[ $RC -eq 0 ] && grep -q "^psql PGPASSWORD=\[plainpw1\]$" "$LOG"' "restore.sh still accepts a plain PGPASSWORD"

echo "--- R2 restore.sh refuses bad setups before it touches the database"
reset; printf '%s\n' "$PW" > "$T/pw"
R "$RESTORE_SH" PGPASSWORD_FILE="$T/pw" PGPASSWORD=other
check '[ $RC -eq 5 ] && echo "$OUT" | grep -q "not both"' "value and file together: exit 5"
reset; R "$RESTORE_SH" PGPASSWORD_FILE="$T/nope"
check '[ $RC -eq 5 ] && echo "$OUT" | grep -q "cannot read PGPASSWORD_FILE"' "missing file: exit 5"
reset; : > "$T/pw"
R "$RESTORE_SH" PGPASSWORD_FILE="$T/pw"
check '[ $RC -eq 5 ] && echo "$OUT" | grep -q "is empty"' "empty file: exit 5"
check '[ ! -s "$LOG" ]' "none of these reached psql or pg_restore"

echo "--- M the tests can fail: scripts with the new code removed must be caught"
reset; printf '%s\n' "$PW" > "$T/pw"
sed '/^  export PGPASSWORD$/d' "$BACKUP_SH" > "$T/backup_mutant.sh"
B "$T/backup_mutant.sh" PGPASSWORD_FILE="$T/pw"
check '! grep -q "^pg_dump PGPASSWORD=\[$PW\]$" "$LOG"' "backup.sh without export: pg_dump does not get the password (B1 would fail)"
reset
sed '/^if \[ -n "\${PGPASSWORD_FILE:-}" \]; then$/,/^fi$/d' "$RESTORE_SH" > "$T/restore_mutant.sh"
R "$T/restore_mutant.sh" PGPASSWORD_FILE="$T/pw"
check '! grep -q "^psql PGPASSWORD=\[$PW\]$" "$LOG"' "restore.sh without the block: psql does not get the password (R1 would fail)"

echo; echo "RESULT: $PASS passed, $FAILN failed"
[ "$FAILN" -eq 0 ]
