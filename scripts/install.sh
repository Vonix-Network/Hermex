#!/usr/bin/env bash
# Hermex native installer (Linux, no root required).
#
# Default mode installs or upgrades a binary under $PREFIX/bin, prepares a
# private profile home, installs the systemd user unit, and verifies the
# installed binary. --uninstall and --rollback reverse/repair an install.
#
# --dry-run prints the complete plan and changes nothing; it never needs root
# or network access.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd)

MODE=install
DRY_RUN=0
PURGE=0
FORCE=0
PREFIX=""
BINARY=""
PROFILE_HOME=""
HOME_DIR=${HOME:-}

die() { printf 'hermes-install: error: %s\n' "$*" >&2; exit 1; }
action() { printf '%s %s\n' "$1" "$2"; }

usage() {
  cat <<'EOF'
Usage: scripts/install.sh [--dry-run] [--prefix DIR] [--home DIR]
                          [--binary PATH] [--force]
       scripts/install.sh --uninstall [--purge] [--dry-run] [--prefix DIR] [--home DIR]
       scripts/install.sh --rollback [--dry-run] [--prefix DIR]

  --dry-run      print every path that would be created, overwritten, kept or
                 removed; make no changes and require no root or network
  --prefix DIR   install prefix (default: $HOME/.local)
  --home DIR     profile home (default: $HERMEX_HOME or $HOME/.hermex)
  --binary PATH  binary to install (default: target/release/hermes-agent-rs,
                 built with cargo when missing)
  --force        allow installing an older version than the recorded stamp
  --uninstall    remove the binary, its lib directory and the user unit
  --purge        with --uninstall, also remove the profile home
  --rollback     restore $PREFIX/lib/hermex/previous over the installed binary
  -h, --help     show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --uninstall) MODE=uninstall ;;
    --rollback) MODE=rollback ;;
    --purge) PURGE=1 ;;
    --force) FORCE=1 ;;
    --prefix)
      [ $# -ge 2 ] || die "--prefix requires a value"
      PREFIX=$2
      shift
      ;;
    --prefix=*) PREFIX=${1#--prefix=} ;;
    --home)
      [ $# -ge 2 ] || die "--home requires a value"
      PROFILE_HOME=$2
      shift
      ;;
    --home=*) PROFILE_HOME=${1#--home=} ;;
    --binary)
      [ $# -ge 2 ] || die "--binary requires a value"
      BINARY=$2
      shift
      ;;
    --binary=*) BINARY=${1#--binary=} ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
  shift
done

[ -n "$HOME_DIR" ] || die "HOME is not set"
if [ "$PURGE" = 1 ] && [ "$MODE" != uninstall ]; then
  die "--purge is only valid with --uninstall"
fi

[ -n "$PREFIX" ] || PREFIX="$HOME_DIR/.local"
case "$PREFIX" in /*) ;; *) die "--prefix must be an absolute path" ;; esac
PREFIX=${PREFIX%/}
[ -n "$PREFIX" ] || die "--prefix must not be /"

[ -n "$PROFILE_HOME" ] || PROFILE_HOME="${HERMEX_HOME:-$HOME_DIR/.hermex}"
case "$PROFILE_HOME" in /*) ;; *) die "--home must be an absolute path" ;; esac
PROFILE_HOME=${PROFILE_HOME%/}
[ -n "$PROFILE_HOME" ] || die "--home must not be /"

if [ "$PURGE" = 1 ]; then
  case "$PROFILE_HOME" in
    / | "$HOME_DIR" | "$PREFIX") die "refusing to purge unsafe profile path: $PROFILE_HOME" ;;
  esac
fi

BIN_PATH="$PREFIX/bin/hermex"
LIB_DIR="$PREFIX/lib/hermex"
PREVIOUS="$LIB_DIR/previous"
VERSION_PATH="$LIB_DIR/VERSION"
UNIT_DIR="$HOME_DIR/.config/systemd/user"
UNIT_PATH="$UNIT_DIR/hermex.service"
UNIT_SOURCE="$REPO_ROOT/packaging/hermex.service"
VERSION_FILE="$REPO_ROOT/packaging/VERSION"

[ -f "$UNIT_SOURCE" ] || die "missing service unit: $UNIT_SOURCE"
[ -f "$VERSION_FILE" ] || die "missing version stamp: $VERSION_FILE"
VERSION=$(head -n 1 "$VERSION_FILE" | tr -d '[:space:]')
[ -n "$VERSION" ] || die "empty version stamp: $VERSION_FILE"

if [ -n "$BINARY" ] && [ ! -x "$BINARY" ]; then
  die "--binary is not executable: $BINARY"
fi

desired_unit() {
  local content
  content=$(cat -- "$UNIT_SOURCE")
  if [ "$PREFIX" != "$HOME_DIR/.local" ]; then
    content=${content//'%h/.local'/$PREFIX}
  fi
  printf '%s\n' "$content"
}

require_version_line() {
  local bin=$1 line
  line=$("$bin" --version 2>/dev/null | head -n 1) || die "binary did not run: $bin"
  if [[ ! $line =~ ^[Hh]ermex[[:space:]]+v?[0-9]+\.[0-9]+\.[0-9]+ ]]; then
    die "binary did not print the version line 'Hermex vX.Y.Z' (got: ${line:-<empty>}): $bin"
  fi
  printf '%s\n' "$line"
}

dir_plan() {
  local path=$1 mode=$2
  if [ -d "$path" ]; then
    action KEEP "$path (existing directory)"
  else
    action CREATE "$path (directory, mode $mode)"
  fi
}

file_plan() {
  local path=$1 label=$2
  if [ -e "$path" ] || [ -L "$path" ]; then
    action OVERWRITE "$path ($label)"
  else
    action CREATE "$path ($label)"
  fi
}

plan_install() {
  local source=$1
  printf 'hermex install plan (dry run)\n'
  printf '  mode:    install\n'
  printf '  prefix:  %s\n' "$PREFIX"
  printf '  profile: %s\n' "$PROFILE_HOME"
  printf '  version: %s\n' "$VERSION"

  dir_plan "$PREFIX" 755
  dir_plan "$PREFIX/bin" 755
  dir_plan "$LIB_DIR" 755

  if [ -z "$BINARY" ] && [ ! -x "$source" ]; then
    action BUILD "cargo build --release --locked (in $REPO_ROOT)"
  fi

  if [ -e "$BIN_PATH" ] || [ -L "$BIN_PATH" ]; then
    if [ -f "$source" ] && cmp -s -- "$source" "$BIN_PATH"; then
      action KEEP "$BIN_PATH (already current)"
    else
      action BACKUP "$BIN_PATH -> $PREVIOUS"
      action OVERWRITE "$BIN_PATH (from $source, mode 0755)"
    fi
  else
    action CREATE "$BIN_PATH (from $source, mode 0755)"
  fi

  if [ -f "$VERSION_PATH" ] &&
    [ "$(head -n 1 "$VERSION_PATH" | tr -d '[:space:]')" = "$VERSION" ]; then
    action KEEP "$VERSION_PATH (version stamp $VERSION)"
  else
    file_plan "$VERSION_PATH" "version stamp $VERSION"
  fi

  dir_plan "$PROFILE_HOME" 0700
  if [ -e "$PROFILE_HOME/config.yaml.example" ]; then
    action KEEP "$PROFILE_HOME/config.yaml.example (never overwritten)"
  else
    action CREATE "$PROFILE_HOME/config.yaml.example (mode 0600)"
  fi
  if [ -e "$PROFILE_HOME/config.yaml" ] || [ -L "$PROFILE_HOME/config.yaml" ]; then
    action PRESERVE "$PROFILE_HOME/config.yaml (user config is never modified)"
  else
    action SKIP "$PROFILE_HOME/config.yaml (installer never creates the user config)"
  fi

  local unit_content
  unit_content=$(desired_unit)
  dir_plan "$UNIT_DIR" 755
  if [ -f "$UNIT_PATH" ] && [ "$(cat -- "$UNIT_PATH")" = "$unit_content" ]; then
    action KEEP "$UNIT_PATH (service unit)"
  else
    file_plan "$UNIT_PATH" "systemd user unit"
  fi
  action NOTE "systemctl --user enable --now hermex.service is the install step"
  action RUN "$BIN_PATH --version"
  printf 'DRY_RUN no changes were made\n'
}

plan_uninstall() {
  printf 'hermex uninstall plan (dry run)\n'
  printf '  prefix:  %s\n' "$PREFIX"
  printf '  profile: %s\n' "$PROFILE_HOME"
  if [ -e "$BIN_PATH" ] || [ -L "$BIN_PATH" ]; then
    action REMOVE "$BIN_PATH"
  else
    action SKIP "$BIN_PATH (absent)"
  fi
  for path in "$BIN_PATH.install" "$VERSION_PATH.tmp" "$UNIT_PATH.install"; do
    if [ -e "$path" ] || [ -L "$path" ]; then
      action REMOVE "$path (leftover from an interrupted install)"
    fi
  done
  if [ -d "$LIB_DIR" ]; then
    action REMOVE "$LIB_DIR (previous binary and version stamp)"
  else
    action SKIP "$LIB_DIR (absent)"
  fi
  if [ -e "$UNIT_PATH" ] || [ -L "$UNIT_PATH" ]; then
    action REMOVE "$UNIT_PATH"
  else
    action SKIP "$UNIT_PATH (absent)"
  fi
  if [ "$PURGE" = 1 ]; then
    action REMOVE "$PROFILE_HOME (profile purged)"
  else
    action KEEP "$PROFILE_HOME (use --uninstall --purge to remove profile data)"
  fi
  printf 'DRY_RUN no changes were made\n'
}

plan_rollback() {
  printf 'hermex rollback plan (dry run)\n'
  printf '  prefix: %s\n' "$PREFIX"
  action RESTORE "$PREVIOUS -> $BIN_PATH"
  action UPDATE "$VERSION_PATH (version reported by the restored binary)"
  action RUN "$BIN_PATH --version"
  printf 'DRY_RUN no changes were made\n'
}

guard_downgrade() {
  local installed
  [ -f "$VERSION_PATH" ] || return 0
  installed=$(head -n 1 "$VERSION_PATH" | tr -d '[:space:]')
  [ -n "$installed" ] || return 0
  [ "$installed" = "$VERSION" ] && return 0
  if [ "$(printf '%s\n%s\n' "$installed" "$VERSION" | sort -V | head -n 1)" = "$VERSION" ]; then
    if [ "$FORCE" = 1 ]; then
      action FORCE "downgrade $installed -> $VERSION"
      return 0
    fi
    die "refusing to downgrade $installed -> $VERSION (pass --force to override)"
  fi
}

resolve_source() {
  if [ -n "$BINARY" ]; then
    printf '%s\n' "$BINARY"
    return 0
  fi
  local candidate="$REPO_ROOT/target/release/hermes-agent-rs"
  if [ ! -x "$candidate" ]; then
    action BUILD "cargo build --release --locked (in $REPO_ROOT)"
    (cd -- "$REPO_ROOT" && cargo build --release --locked --bin hermes-agent-rs)
  fi
  [ -x "$candidate" ] || die "build did not produce $candidate"
  printf '%s\n' "$candidate"
}

write_config_example() {
  local path="$PROFILE_HOME/config.yaml.example"
  if [ -e "$path" ] || [ -L "$path" ]; then
    return 0
  fi
  cat >"$path" <<'EOF'
# Hermex configuration example.
#
# Copy this file to config.yaml and edit it there. The installer and updater
# never create or overwrite config.yaml, so edits survive upgrades.
# Built-in defaults apply for every key left out; run `hermex config check`
# to see the effective shape and version stamp.
EOF
  chmod 600 -- "$path"
}

install_binary() {
  local source=$1
  if [ -f "$BIN_PATH" ]; then
    if cmp -s -- "$source" "$BIN_PATH"; then
      action KEEP "$BIN_PATH (already current)"
      return 0
    fi
    install -m 755 -- "$BIN_PATH" "$PREVIOUS"
    action BACKUP "$BIN_PATH -> $PREVIOUS"
  fi
  install -m 755 -- "$source" "$BIN_PATH.install"
  mv -f -- "$BIN_PATH.install" "$BIN_PATH"
  action INSTALL "$BIN_PATH"
}

write_version() {
  local value=$1
  printf '%s\n' "$value" >"$VERSION_PATH.tmp"
  chmod 644 -- "$VERSION_PATH.tmp"
  mv -f -- "$VERSION_PATH.tmp" "$VERSION_PATH"
  action WRITE "$VERSION_PATH ($value)"
}

install_unit() {
  local content
  content=$(desired_unit)
  install -d -m 755 -- "$UNIT_DIR"
  if [ -f "$UNIT_PATH" ] && [ "$(cat -- "$UNIT_PATH")" = "$content" ]; then
    action KEEP "$UNIT_PATH (already current)"
    return 0
  fi
  printf '%s\n' "$content" >"$UNIT_PATH.install"
  chmod 644 -- "$UNIT_PATH.install"
  mv -f -- "$UNIT_PATH.install" "$UNIT_PATH"
  action INSTALL "$UNIT_PATH"
}

run_install() {
  if [ "$DRY_RUN" = 1 ]; then
    local plan_source=${BINARY:-"$REPO_ROOT/target/release/hermes-agent-rs"}
    plan_install "$plan_source"
    return 0
  fi

  guard_downgrade
  local source line
  source=$(resolve_source)
  line=$(require_version_line "$source")
  action VERIFIED "$line from $source"

  install -d -m 755 -- "$PREFIX" "$PREFIX/bin" "$LIB_DIR"
  install -d -m 700 -- "$PROFILE_HOME"
  write_config_example
  install_binary "$source"
  write_version "$VERSION"
  install_unit

  line=$(require_version_line "$BIN_PATH")
  printf '\ninstalled hermex %s at %s\n' "$VERSION" "$BIN_PATH"
  printf 'profile: %s (mode 0700)\n' "$PROFILE_HOME"
  printf 'service: %s\n' "$UNIT_PATH"
  printf 'enable:  systemctl --user enable --now hermex.service\n'
  printf 'verified: %s\n' "$line"
}

remove_file() {
  local path=$1
  if [ -e "$path" ] || [ -L "$path" ]; then
    rm -f -- "$path"
    action REMOVE "$path"
  fi
}

purge_profile() {
  case "$PROFILE_HOME" in
    / | "$HOME_DIR" | "$PREFIX")
      die "refusing to purge unsafe profile path: $PROFILE_HOME"
      ;;
  esac
  if [ -e "$PROFILE_HOME" ] || [ -L "$PROFILE_HOME" ]; then
    rm -rf -- "$PROFILE_HOME"
    action REMOVE "$PROFILE_HOME (purged)"
  fi
}

run_uninstall() {
  if [ "$DRY_RUN" = 1 ]; then
    plan_uninstall
    return 0
  fi
  remove_file "$BIN_PATH"
  remove_file "$BIN_PATH.install"
  remove_file "$VERSION_PATH.tmp"
  remove_file "$UNIT_PATH.install"
  if [ -d "$LIB_DIR" ]; then
    rm -rf -- "$LIB_DIR"
    action REMOVE "$LIB_DIR"
  fi
  remove_file "$UNIT_PATH"
  rmdir --ignore-fail-on-non-empty -- "$PREFIX/bin" "$PREFIX/lib" 2>/dev/null || true
  if [ "$PURGE" = 1 ]; then
    purge_profile
  else
    printf 'kept profile %s (use --uninstall --purge to remove it)\n' "$PROFILE_HOME"
  fi
}

run_rollback() {
  if [ ! -f "$PREVIOUS" ]; then
    die "no previous binary at $PREVIOUS; nothing to roll back"
  fi
  if [ "$DRY_RUN" = 1 ]; then
    plan_rollback
    return 0
  fi
  install -d -m 755 -- "$PREFIX/bin"
  install -m 755 -- "$PREVIOUS" "$BIN_PATH.rollback"
  mv -f -- "$BIN_PATH.rollback" "$BIN_PATH"
  action RESTORE "$PREVIOUS -> $BIN_PATH"
  local line version
  line=$(require_version_line "$BIN_PATH")
  version=${line#Hermex }
  version=${version#v}
  version=${version%% *}
  write_version "$version"
  printf 'verified: %s\n' "$line"
}

case "$MODE" in
  install) run_install ;;
  uninstall) run_uninstall ;;
  rollback) run_rollback ;;
  *) die "unknown mode: $MODE" ;;
esac
