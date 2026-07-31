#!/bin/sh
set -eu

command -v git >/dev/null 2>&1 || {
  echo "git is required to install Phi" >&2
  exit 1
}

temporary=$(mktemp -d "${TMPDIR:-/tmp}/phi-install.XXXXXX")
cleanup() {
  rm -rf "$temporary"
}
trap cleanup 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

checkout="$temporary/phi"
git clone --depth 1 https://github.com/stjepangolemac/phi.git "$checkout"
"$checkout/install.sh" "$@"
