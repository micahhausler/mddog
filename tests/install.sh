#!/bin/sh
# Installs a stand-in mdd with install.sh, then checks that the line it gives each shell puts mdd on the PATH.
set -eu
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'chmod -R u+w "$work" && rm -rf "$work"' EXIT
fail() { echo "tests/install.sh: $*" >&2; exit 1; }

printf '#!/bin/sh\necho mdd stand-in\n' > "$work/mdd"
chmod 755 "$work/mdd"
for os in linux macos; do for arch in x86_64 arm64; do
  tar czf "$work/mdd-$os-$arch.tar.gz" -C "$work" mdd
  (cd "$work" && shasum -a 256 "mdd-$os-$arch.tar.gz" > "mdd-$os-$arch.tar.gz.sha256")
done; done
install() { HOME=$work/$1 MDDOG_RELEASE_URL=file://$work MDDOG_INSTALL_DIR=$2 SHELL=/bin/$1 PATH=${3:-}/usr/bin:/bin:/usr/sbin:/sbin ./install.sh; }

for shell in zsh bash fish; do
  mkdir -p "$work/$shell"
  out=$(install "$shell" "$work/$shell/my bin") || fail "the install failed for $shell"
  hint=$(printf '%s\n' "$out" | grep -E '^    (echo |fish_add_path )' | sed 's/^    //')
  case $shell in
    fish) [ "$hint" = 'fish_add_path ~/my bin' ] || fail "fish gets: $hint" ;;
    *)
      HOME=$work/$shell sh -c "$hint"
      rc=$(cd "$work/$shell" && ls -A | grep -E '^\.(zshrc|bashrc|bash_profile)$') || fail "$shell: the hint wrote no file"
      case $shell:$rc in zsh:.zshrc | bash:.bash*) ;; *) fail "$shell does not read $rc" ;; esac
      HOME=$work/$shell PATH=/usr/bin:/bin sh -c ". \"\$HOME/$rc\" && mdd" | grep -q stand-in || fail "$shell: mdd is not on the PATH after: $hint"
      ;;
  esac
done

mkdir "$work/full"
printf '#!/bin/sh\nexit 1\n' > "$work/full/mv"
chmod 755 "$work/full/mv"
if install zsh "$work/full/bin" "$work/full:" > /dev/null 2>&1; then fail "it says it installed mdd, and a step failed"; fi
