#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "${script_dir}/.." && pwd)"

package_name="qsp-agent"
binary_name="qspd"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "${repo_root}/qsp-agent/Cargo.toml" | head -n 1)"
architecture="$(dpkg --print-architecture)"
binary_path="${repo_root}/target/release/${binary_name}"

if [[ -z "${version}" ]]; then
    echo "Failed to determine package version" >&2
    exit 1
fi

if [[ ! -x "${binary_path}" ]]; then
    echo "Missing release binary at ${binary_path}" >&2
    exit 1
fi

build_root="${repo_root}/target/package/${package_name}_${version}_${architecture}"
package_root="${build_root}/root"
debian_dir="${package_root}/DEBIAN"
output_dir="${repo_root}/dist"

join_dependencies() {
    awk 'BEGIN { first = 1 } { if (!first) printf ", "; printf "%s", $0; first = 0 } END { print "" }'
}

shared_library_packages() {
    local binary="$1"
    local library
    local package_line

    ldd "${binary}" \
        | awk '/=> \// { print $3 } /^[[:space:]]*\// { print $1 }' \
        | while read -r library; do
            # With merged /usr, ldd reports /lib/... while dpkg registered the
            # file under /usr/lib/..., so look the resolved path up first.
            if package_line="$(
                    { dpkg-query -S "$(realpath "${library}")" 2>/dev/null \
                        || dpkg-query -S "${library}" 2>/dev/null; } | sed -n '1p'
                )" \
                && [[ -n "${package_line}" ]]
            then
                printf '%s\n' "${package_line%%:*}"
            else
                # A missing dependency gives a package that cannot start, so stop here.
                printf 'error: no package found for shared library %s\n' "${library}" >&2
                return 1
            fi
        done
}

# Highest glibc symbol version the binary needs, as the minimum libc6 version.
minimum_glibc_version() {
    objdump -T "$1" \
        | grep -o 'GLIBC_[0-9][0-9.]*' \
        | sed 's/^GLIBC_//' \
        | sort -u -V \
        | tail -n 1
}

rm -rf "${build_root}"
mkdir -p \
    "${debian_dir}" \
    "${package_root}/usr/bin" \
    "${package_root}/lib/systemd/system" \
    "${package_root}/usr/share/man/man1" \
    "${package_root}/usr/share/doc/${package_name}/examples"

install -m 0755 "${binary_path}" "${package_root}/usr/bin/${binary_name}"
# The configuration is not a conffile: the user always edits it (agent Id and secret), so each release that changed it
# made dpkg ask which version to keep. The package ships an example, and postinst creates /etc/qsp-agent/config.toml
# from it when there is none; an upgrade never touches that file.
install -m 0644 "${repo_root}/package/config.toml" \
    "${package_root}/usr/share/doc/${package_name}/examples/config.toml"
install -m 0644 "${repo_root}/package/systemd/qsp-agent.service" \
    "${package_root}/lib/systemd/system/qsp-agent.service"
install -m 0644 "${repo_root}/package/man/${binary_name}.1" \
    "${package_root}/usr/share/man/man1/${binary_name}.1"
gzip -n -9 "${package_root}/usr/share/man/man1/${binary_name}.1"
install -m 0644 "${repo_root}/Readme.md" \
    "${package_root}/usr/share/doc/${package_name}/README.md"
install -m 0644 "${repo_root}/COPYING" \
    "${package_root}/usr/share/doc/${package_name}/copyright"
install -m 0644 "${repo_root}/package/README.Debian" \
    "${package_root}/usr/share/doc/${package_name}/README.Debian"
install -m 0755 "${repo_root}/package/debian/postinst" "${debian_dir}/postinst"
install -m 0755 "${repo_root}/package/debian/prerm" "${debian_dir}/prerm"
install -m 0755 "${repo_root}/package/debian/postrm" "${debian_dir}/postrm"

glibc_version="$(minimum_glibc_version "${package_root}/usr/bin/${binary_name}")"
if [[ -z "${glibc_version}" ]]; then
    echo "Failed to determine the minimum glibc version" >&2
    exit 1
fi

library_packages="$(shared_library_packages "${package_root}/usr/bin/${binary_name}")"

# libc6 gets a minimum version: without it apt would install the package on an
# older distribution where the binary does not start.
dependencies="$(
    {
        printf 'adduser\n'
        # The certificates that verify the TLS connections: the https /agent-config request and wss://
        printf 'ca-certificates\n'
        printf '%s\n' "${library_packages}"
    } | sort -u | sed "s/^libc6\$/libc6 (>= ${glibc_version})/" | join_dependencies
)"

if [[ -z "${dependencies}" ]]; then
    echo "Failed to determine shared library dependencies" >&2
    exit 1
fi

sed \
    -e "s/@PACKAGE_NAME@/${package_name}/g" \
    -e "s/@VERSION@/${version}/g" \
    -e "s/@ARCHITECTURE@/${architecture}/g" \
    -e "s/@DEPENDENCIES@/${dependencies}/g" \
    "${repo_root}/package/debian/control.in" > "${debian_dir}/control"

(
    cd "${package_root}"
    find . -path './DEBIAN' -prune -o -type f -print0 \
        | xargs -0 md5sum > "${debian_dir}/md5sums"
)

mkdir -p "${output_dir}"
dpkg-deb --build --root-owner-group "${package_root}" \
    "${output_dir}/${package_name}_${version}_${architecture}.deb"
