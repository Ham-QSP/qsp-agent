#!/usr/bin/env bash
# Checks the configuration file across package upgrades, in a Debian container (needs docker, no Rust build):
# an upgrade must not ask about /etc/qsp-agent/config.toml, nor touch what the user wrote in it.
#
#   package/test-upgrade.sh [OLD_REF]
#
# OLD_REF is the git ref of the package to upgrade from (default: the latest tag).
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
old_ref="${1:-$(git -C "${repo_root}" describe --tags --abbrev=0)}"
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

# The package files of a ref, and of the working tree, in the layout build-deb.sh expects
mkdir -p "${work}/old" "${work}/new"
git -C "${repo_root}" archive "${old_ref}" package Readme.md COPYING qsp-agent/Cargo.toml | tar -x -C "${work}/old"
(cd "${repo_root}" && tar -c package Readme.md COPYING qsp-agent/Cargo.toml) | tar -x -C "${work}/new"
# Two versions to upgrade between (the real ones may be equal)
sed -i.bak 's/^version = ".*"/version = "98.0.0"/' "${work}/old/qsp-agent/Cargo.toml"
sed -i.bak 's/^version = ".*"/version = "99.0.0"/' "${work}/new/qsp-agent/Cargo.toml"
# The new version changes its example configuration, as most releases do: the case that asked a question
echo "# changed by the new version" >> "${work}/new/package/config.toml"

cat > "${work}/inside.sh" <<'INSIDE'
#!/usr/bin/env bash
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends dpkg-dev binutils adduser ca-certificates >/dev/null

# A dynamic executable stands for the agent: only the packaging is under test
build() {
    local dir="$1"
    mkdir -p "${dir}/target/release"
    cp /bin/true "${dir}/target/release/qspd"
    (cd "${dir}" && bash package/build-deb.sh >/dev/null)
}
build /work/old
build /work/new
OLD=/work/old/dist/qsp-agent_98.0.0_*.deb
NEW=/work/new/dist/qsp-agent_99.0.0_*.deb

fail() { echo "FAIL: $*" >&2; exit 1; }
# dpkg asks about a configuration file with "Configuration file '...'" ; with no terminal it keeps the old one
install_deb() {
    rc=0
    dpkg -i "$@" </dev/null >/work/dpkg.log 2>&1 || rc=$?
    cat /work/dpkg.log
    asked && fail "dpkg asked about the configuration file"
    [ "${rc}" = 0 ] || fail "dpkg failed with ${rc}"
    return 0
}
asked() { grep -q "Configuration file" /work/dpkg.log; }
reset() { dpkg --purge qsp-agent >/dev/null 2>&1 || true; rm -rf /etc/qsp-agent; }

echo "== upgrade, the user edited the configuration"
reset
install_deb $OLD >/dev/null
sed -i 's/^agentId = .*/agentId = "my-agent"/' /etc/qsp-agent/config.toml
install_deb $NEW >/dev/null
grep -q '^agentId = "my-agent"' /etc/qsp-agent/config.toml || fail "the edit of the user was lost"
[ "$(stat -c '%U:%G %a' /etc/qsp-agent/config.toml)" = "root:qsp-agent 640" ] || fail "owner or mode of the configuration"
[ -f /usr/share/doc/qsp-agent/examples/config.toml ] || fail "no example configuration"
ls /etc/qsp-agent/ | grep -v '^config.toml$' && fail "stray files in /etc/qsp-agent"
dpkg-query -W -f='${Conffiles}\n' qsp-agent | grep -v obsolete | grep -q . && fail "the configuration is still a conffile"

echo "== upgrade, the configuration was not edited"
reset
install_deb $OLD >/dev/null
install_deb $NEW >/dev/null
[ -f /etc/qsp-agent/config.toml ] || fail "no configuration after the upgrade"

echo "== upgrade again, the example changes"
echo '# a new option' >> /usr/share/doc/qsp-agent/examples/config.toml
sed -i 's/^agentId = .*/agentId = "my-agent"/' /etc/qsp-agent/config.toml
sed -i 's/^version = ".*"/version = "99.1.0"/' /work/new/qsp-agent/Cargo.toml
echo '# another new option' >> /work/new/package/config.toml
(cd /work/new && bash package/build-deb.sh >/dev/null)
install_deb /work/new/dist/qsp-agent_99.1.0_*.deb >/dev/null
grep -q '^agentId = "my-agent"' /etc/qsp-agent/config.toml || fail "the edit of the user was lost"
grep -q 'another new option' /usr/share/doc/qsp-agent/examples/config.toml || fail "the example was not updated"

echo "== fresh install"
reset
install_deb $NEW >/dev/null
cmp /etc/qsp-agent/config.toml /usr/share/doc/qsp-agent/examples/config.toml || fail "the configuration is not the example"
[ "$(stat -c '%U:%G %a' /etc/qsp-agent/config.toml)" = "root:qsp-agent 640" ] || fail "owner or mode of the configuration"

echo "== remove keeps the configuration, purge deletes it"
dpkg --remove qsp-agent >/dev/null
[ -f /etc/qsp-agent/config.toml ] || fail "remove deleted the configuration"
dpkg --purge qsp-agent >/dev/null
[ ! -e /etc/qsp-agent/config.toml ] || fail "purge kept the configuration"

echo "OK"
INSIDE

docker run --rm -v "${work}:/work" debian:bookworm bash /work/inside.sh
