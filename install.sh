#!/bin/sh
set -eu

force_skill=false
if [ "${1-}" = "--force-skill" ]; then
  force_skill=true
  shift
fi
if [ "$#" -ne 0 ]; then
  echo "usage: ./install.sh [--force-skill]" >&2
  exit 2
fi

repo_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
source_skill="$repo_dir/skills/phi"
if [ -n "${PHI_HOME-}" ]; then
  phi_home=$PHI_HOME
else
  : "${HOME:?HOME or PHI_HOME must be set}"
  phi_home="$HOME/.phi"
fi
skills_dir="$phi_home/skills"
destination="$skills_dir/phi"
marker=".installed-by-phi"
marker_text="Managed by Phi's install.sh. Rerun the installer to update."
backup="$skills_dir/.phi-install-backup"

mkdir -p "$skills_dir"
if [ -e "$backup" ] || [ -L "$backup" ]; then
  if [ ! -e "$destination" ] && [ ! -L "$destination" ]; then
    mv "$backup" "$destination"
    echo "Recovered the Phi skill from an interrupted installation." >&2
  elif grep -Fqx "$marker_text" "$destination/$marker" 2>/dev/null; then
    rm -rf "$backup"
    echo "Removed the old Phi skill backup from a completed installation." >&2
  else
    echo "refusing to remove stale installer backup: $backup" >&2
    echo "inspect and remove it before rerunning the installer" >&2
    exit 1
  fi
fi

check_destination() {
  if [ -e "$destination" ] || [ -L "$destination" ]; then
    if ! grep -Fqx "$marker_text" "$destination/$marker" 2>/dev/null &&
      ! diff -qr "$source_skill" "$destination" >/dev/null 2>&1
    then
      if [ "$force_skill" != true ]; then
        echo "refusing to replace unmanaged skill: $destination" >&2
        echo "move it aside, or rerun with --force-skill" >&2
        exit 1
      fi
    fi
  fi
}

check_destination
cargo install --path "$repo_dir/crates/phi-cli" --locked --force

staging=$(mktemp -d "$skills_dir/.phi-install.XXXXXX")
cleanup() {
  if [ -e "$backup" ] || [ -L "$backup" ]; then
    if [ ! -e "$destination" ] && [ ! -L "$destination" ]; then
      mv "$backup" "$destination" || true
    else
      rm -rf "$backup"
    fi
  fi
  rm -rf "$staging"
}
trap cleanup 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
cp -R "$source_skill/." "$staging/"
printf '%s\n' "$marker_text" > "$staging/$marker"

check_destination
if [ -e "$destination" ] || [ -L "$destination" ]; then
  mv "$destination" "$backup"
  if ! mv "$staging" "$destination"; then
    mv "$backup" "$destination"
    exit 1
  fi
  rm -rf "$backup"
else
  mv "$staging" "$destination"
fi
trap - 0 HUP INT TERM

echo "Installed Phi and its operator skill."
echo "Skill: $destination/SKILL.md"
