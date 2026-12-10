#!/bin/sh
# Builds Sunbird's Linux packages: .deb, .rpm, Arch .pkg.tar.zst and a
# relocatable .tar.gz per architecture, with SHA256SUMS, in target/packages.
#
#   scripts/package-linux.sh                         x86_64 and aarch64
#   scripts/package-linux.sh --arch x86_64
#   scripts/package-linux.sh --loader x86_64=/path/libphoenix-linux-x86_64.so
#
# Without --loader it builds the loader the way nix/release.nix does, against
# glibc 2.35 with cargo-zigbuild. Needs cargo, cargo-zigbuild, zig, clang,
# readelf and nfpm, for example from
#   nix shell nixpkgs#nfpm nixpkgs#cargo-zigbuild nixpkgs#zig nixpkgs#clang
# SUNBIRD_VERSION and SUNBIRD_PRERELEASE stamp the loader as in
# crates/runtime/build.rs, and SUNBIRD_MAINTAINER fills the packages' field.
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
out=$repo/target/packages
archs=
loaders=
release=${SUNBIRD_PACKAGE_RELEASE:-1}
while [ $# -gt 0 ]; do
   case $1 in
      --arch) archs="$archs $2"; shift ;;
      --arch=*) archs="$archs ${1#--arch=}" ;;
      --loader) loaders="$loaders $2"; shift ;;
      --loader=*) loaders="$loaders ${1#--loader=}" ;;
      --out) out=$2; shift ;;
      --out=*) out=${1#--out=} ;;
      -h | --help) sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
      *) echo "unknown argument $1" >&2; exit 2 ;;
   esac
   shift
done
for spec in $loaders; do
   archs="$archs ${spec%%=*}"
done
[ -n "$archs" ] || archs='x86_64 aarch64'
archs=$(printf '%s\n' $archs | awk '!seen[$0]++')

need() {
   for tool; do
      command -v "$tool" >/dev/null 2>&1 || {
         echo "$tool is missing: nix shell nixpkgs#nfpm nixpkgs#cargo-zigbuild nixpkgs#zig nixpkgs#clang" >&2
         exit 1
      }
   done
}
need nfpm readelf tar gzip sha256sum

# Dotted and numeric, so dpkg, rpm and pacman all sort a later commit higher
# than the workspace version and than an earlier commit.
workspace=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$repo/Cargo.toml")
stamp=$(cd "$repo" && TZ=UTC0 git log -1 --no-show-signature --format=%cd --date=format-local:%Y%m%d%H%M 2>/dev/null || true)
version=${SUNBIRD_PACKAGE_VERSION:-$workspace${stamp:+.$stamp}}

build_loader() {
   arch=$1
   need cargo cargo-zigbuild zig clang
   export ZIG_GLOBAL_CACHE_DIR=${ZIG_GLOBAL_CACHE_DIR:-$repo/target/zig-cache}
   # sunhook-sys compiles its C with clang by name, which would read this
   # machine's glibc headers: 2.38's redirect sscanf to __isoc23_sscanf and
   # declare strlcpy, neither of which 2.35 has. zig ships 2.35's headers, and
   # crates/hook defines the strlcpy the recorder calls.
   libc=$(zig env | sed -n 's/.*"lib_dir": *"\([^"]*\)".*/\1/p; s/^ *\.lib_dir = "\([^"]*\)".*/\1/p')/libc/include
   [ -d "$libc/generic-glibc" ] || { echo "no glibc headers under $libc" >&2; exit 1; }
   decl=$repo/target/glibc-2.35-strlcpy.h
   mkdir -p "$repo/target"
   # -include reaches sunhook's .S glue too, which can't parse C.
   printf '#ifndef __ASSEMBLER__\n#include <stddef.h>\nsize_t strlcpy(char *, const char *, size_t);\n#endif\n' >"$decl"
   # zig 0.15 and later name the x86-64 headers by family.
   case $arch in x86_64) family=x86 ;; *) family=$arch ;; esac
   [ -d "$libc/$arch-linux-gnu" ] && family=$arch
   flags="-D__GLIBC_MINOR__=35 -isystem $libc/$family-linux-gnu -isystem $libc/generic-glibc"
   flags="$flags -isystem $libc/$family-linux-any -isystem $libc/any-linux-any -include $decl"
   eval "export CFLAGS_${arch}_unknown_linux_gnu=\"\$flags\""
   (cd "$repo" && cargo zigbuild --locked --release --target "$arch-unknown-linux-gnu.2.35" -p phoenix-loader >&2)
   echo "$repo/target/$arch-unknown-linux-gnu/release/libphoenix.so"
}

mkdir -p "$out"
for arch in $archs; do
   case $arch in
      x86_64) nfpm_arch=amd64 machine='X86-64' ;;
      aarch64) nfpm_arch=arm64 machine='AArch64' ;;
      *) echo "Sunbird has Linux loaders for x86_64 and aarch64 only, not $arch" >&2; exit 1 ;;
   esac
   so=
   for spec in $loaders; do
      [ "${spec%%=*}" = "$arch" ] && so=${spec#*=}
   done
   [ -n "$so" ] || so=$(build_loader "$arch") || exit 1
   [ -f "$so" ] || { echo "no loader at $so" >&2; exit 1; }

   # The launcher refuses a loader built for another machine, and ld.so would
   # skip it silently.
   readelf -h "$so" | grep -q "Machine: *.*$machine" || {
      echo "$so is not an $arch library" >&2
      exit 1
   }
   glibc=$(readelf --dyn-syms -W "$so" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -n 1)
   case $glibc in
      GLIBC_2.[0-9] | GLIBC_2.[0-2][0-9] | GLIBC_2.3[0-5] | '') ;;
      *) echo "$so needs $glibc, newer than the 2.35 Discord's AppImage runs on" >&2; exit 1 ;;
   esac
   # ld.so binds every import at load (BIND_NOW), so one glibc lacks kills
   # Discord before main. Versioned imports were checked above; an unversioned
   # strong one comes from headers newer than 2.35.
   missing=$(readelf --dyn-syms -W "$so" | awk '$7 == "UND" && $5 == "GLOBAL" && $8 != "" && $8 !~ /@/ { print $8 }')
   [ -z "$missing" ] || { echo "$so imports $(echo $missing) without a glibc version" >&2; exit 1; }
   loader_version=$(grep -ao 'phoenix-version:[A-Za-z0-9._-]*;' "$so" | head -n 1 | sed 's/^phoenix-version://; s/;$//')
   [ -n "$loader_version" ] || { echo "$so has no phoenix-version marker" >&2; exit 1; }

   stage=$out/stage-$arch
   rm -rf "$stage"
   install -Dm755 "$repo/packaging/linux/sunbird" "$stage/usr/bin/sunbird"
   install -Dm644 "$so" "$stage/usr/lib/sunbird/libphoenix.so"
   printf '%s\n' "$loader_version" >"$stage/usr/lib/sunbird/version"
   install -Dm755 "$repo/scripts/sunbird-linux.sh" "$stage/usr/lib/sunbird/sunbird-linux.sh"
   install -Dm755 "$repo/scripts/install-discord.sh" "$stage/usr/lib/sunbird/install-discord.sh"
   install -Dm644 "$repo/packaging/linux/sunbird.desktop" "$stage/usr/share/applications/sunbird.desktop"
   install -Dm644 "$repo/packaging/linux/sunbird-gate-only.desktop" \
      "$stage/usr/share/applications/sunbird-gate-only.desktop"
   install -Dm644 "$repo/packaging/linux/sunbird.svg" "$stage/usr/share/icons/hicolor/scalable/apps/sunbird.svg"
   install -Dm644 "$repo/README.md" "$stage/usr/share/doc/sunbird/README.md"
   install -Dm644 "$repo/LICENSE" "$stage/usr/share/licenses/sunbird/LICENSE"

   for packager in deb rpm archlinux; do
      (cd "$stage" && NFPM_ARCH=$nfpm_arch SUNBIRD_PACKAGE_VERSION=$version \
         SUNBIRD_PACKAGE_RELEASE=$release \
         SUNBIRD_MAINTAINER=${SUNBIRD_MAINTAINER:-Sunbird contributors} \
         nfpm package --config "$repo/packaging/linux/nfpm.yaml" --packager "$packager" --target "$out/" >&2)
   done

   # usr/ unpacked anywhere: bin/sunbird finds lib/sunbird beside it.
   name=sunbird-$version-linux-$arch
   rm -rf "$out/$name"
   cp -a "$stage/usr" "$out/$name"
   tar -C "$out" --owner=0 --group=0 --sort=name -czf "$out/$name.tar.gz" "$name"
   rm -rf "$out/$name" "$stage"
   echo "sunbird $version for $arch, loader $loader_version ($glibc)" >&2
done

(cd "$out" && sha256sum -- *.deb *.rpm *.pkg.tar.zst *.tar.gz >SHA256SUMS && cat SHA256SUMS)
