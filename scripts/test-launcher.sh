#!/bin/sh
# Runs scripts/sunbird-linux.sh and the launcher it writes against a fake site,
# with a throwaway key in place of the release keys, and checks that only
# downloads a signed version.json lists get installed or run.
#
#   sh scripts/test-launcher.sh
#
# Needs ssh-keygen (OpenSSH 8.1 or later), sha256sum and gzip. No network: a
# curl stand-in on PATH serves the site from a temporary folder.
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
site=$t/site
home=$t/data/sunbird
mkdir -p "$site/plugins" "$t/bin" "$t/home"
case $(uname -m) in
   aarch64 | arm64) platform=linux-aarch64 ;;
   *) platform=linux-x86_64 ;;
esac
loader=libphoenix-$platform.so

cat >"$t/bin/curl" <<'EOF'
#!/bin/sh
# Serves <scheme>://<host>/<path> from $SITE_DIR, failing like curl -f.
out= url=
while [ $# -gt 0 ]; do
   case $1 in
      -o) out=$2 && shift ;;
      --max-time | --proto | --proto-redir) shift ;;
      -*) ;;
      *) url=$1 ;;
   esac
   shift
done
file=$SITE_DIR/${url#*://*/}
[ -f "$file" ] || exit 22
if [ -n "$out" ]; then cp "$file" "$out"; else cat "$file"; fi
# Stands in for another start that acts while this one downloads.
[ -z "${ON_FETCH:-}" ] || sh -c "$ON_FETCH" sh "$url"
EOF
chmod +x "$t/bin/curl"
printf '#!/bin/sh\ntouch "%s/discord.ran"\n' "$t" >"$t/discord"
chmod +x "$t/discord"
printf '#!/bin/sh\necho "$*" >>"%s/notified"\n' "$t" >"$t/bin/notify-send"
chmod +x "$t/bin/notify-send"
# Every tool on PATH but ssh-keygen, for a machine without OpenSSH.
mkdir "$t/nokeygen"
IFS=:
for dir in $PATH; do
   for tool in "$dir"/*; do
      name=${tool##*/}
      # The first one on PATH wins, as in a lookup.
      [ "$name" = ssh-keygen ] || ln -s "$tool" "$t/nokeygen/$name" 2>/dev/null || true
   done
done
unset IFS
export SITE_DIR="$site" PATH="$t/bin:$PATH" HOME="$t/home" XDG_DATA_HOME="$t/data"

ssh-keygen -q -t ed25519 -N '' -C test -f "$t/key"
ssh-keygen -q -t ed25519 -N '' -C other -f "$t/other"
sed "s|ssh-ed25519 [A-Za-z0-9+/=]*|$(cut -d' ' -f1,2 "$t/key.pub")|" \
   "$repo/scripts/sunbird-linux.sh" >"$site/plugins/sunbird-linux.sh"

crc() { gzip -c <"$1" | tail -c8 | od -An -N4 -tu4 | tr -d ' \n'; }
sha() { sha256sum <"$1" | cut -c1-64; }
# Writes version.json for loader version $1 into the site folder $2 (the
# stable root by default) from the files it serves, in the layout
# web/tools/bundle-plugins.ts writes: sha256 after the CRC maps, then
# discord_loaders. With $kept_release set, that maps Discord build 0.1.0.2498
# to the loader $kept_version, whose genuine bytes are $kept_file.
manifest() {
   d=${2:-$site}
   kept_sha= kept_map=
   if [ -n "${kept_release:-}" ]; then
      kept_sha=$(printf ',\n    "loaders/%s/%s": "%s"' "$kept_release" "$loader" "$(sha "$kept_file")")
      kept_map=$(printf '\n    "0.1.0.2498": {\n      "release": "%s",\n      "version": "%s",\n      "crcs": {\n        "%s": %s\n      }\n    }\n  ' \
         "$kept_release" "$kept_version" "$platform" "$(crc "$kept_file")")
   fi
   cat >"$d/version.json" <<EOF
{
  "loader": "$1",
  "loader_crcs": {
    "$loader": $(crc "$d/plugins/$loader")
  },
  "launcher_crcs": {
    "sunbird-linux.sh": $(crc "$d/plugins/sunbird-linux.sh")
  },
  "plugins": {},
  "wasm_plugins": {},
  "sha256": {
    "$loader": "$(sha "$d/plugins/$loader")",
    "sunbird-linux.sh": "$(sha "$d/plugins/sunbird-linux.sh")"$kept_sha
  },
  "discord_loaders": {$kept_map}
}
EOF
}
# Signs the version.json in site folder $2 (the stable root by default) with key $1.
sign() {
   rm -f "${2:-$site}/version.json.sig"
   ssh-keygen -Y sign -f "$1" -n sunbird-update "${2:-$site}/version.json" 2>/dev/null ||
      fail "ssh-keygen signs version.json"
}
fail() {
   echo "not ok: $1" >&2
   exit 1
}
# The installed loader is still $2's bytes, stamped with version $3.
installed() {
   { cmp -s "$home/libphoenix.so" "$t/$2" && [ "$(cat "$home/version")" = "$3" ]; } || fail "$1"
   echo "ok: $1"
}
update() { "$home/sunbird" --update >/dev/null 2>&1 || true; }

# Both launchers trust the keys crates/runtime/src/signed.rs lists in KEYS.
keys=$(sed -n 's/^ *"\(AAAAC3NzaC1lZDI1NTE5[A-Za-z0-9+/=]*\)",$/\1/p' "$repo/crates/runtime/src/signed.rs" | sort)
[ "$(printf '%s\n' "$keys" | wc -l)" -eq 2 ] || fail "signed.rs lists two keys"
for script in sunbird-linux.sh sunbird-macos.sh; do
   [ "$(grep -o 'ssh-ed25519 [A-Za-z0-9+/=]*' "$repo/scripts/$script" | cut -d' ' -f2 | sort)" = "$keys" ] ||
      fail "$script trusts the keys signed.rs lists"
done
echo "ok: the launchers trust the keys signed.rs lists"

v0=2026.12.05.1100-0000000 v1=2026.12.05.1200-1111111 v2=2026.12.05.1300-2222222
v3=2026.12.05.1400-3333333 v4=2026.12.05.1500-4444444 pre=2026.12.05.1600-5555555-pre.1
# Each carries its version the way crates/runtime/src/update.rs builds it in.
fake() { printf 'loader phoenix-version:%s;\n' "$2" >"$t/loader$1"; }
fake 0 $v0 && fake 1 $v1 && fake 2 $v2 && fake 3 $v3 && fake 4 $v4 && fake p $pre
cp "$t/loader1" "$site/plugins/$loader"
manifest $v1
sign "$t/key"
sh "$site/plugins/sunbird-linux.sh" "$t/discord" >/dev/null 2>&1 || fail "the installer runs"
installed "a signed loader installs" loader1 $v1

cp "$t/loader2" "$site/plugins/$loader"
manifest $v2
sign "$t/key"
cp "$t/loader0" "$site/plugins/$loader"
update
installed "a loader whose hash differs is refused" loader1 $v1

cp "$t/loader2" "$site/plugins/$loader"
manifest $v2
sign "$t/key"
printf ' ' >>"$site/version.json"
update
installed "a version.json changed after signing is refused" loader1 $v1

manifest $v2
sign "$t/key"
printf '%s' "$(cat "$site/version.json")" >"$t/trimmed" && mv "$t/trimmed" "$site/version.json"
update
installed "a version.json whose last newline was dropped is refused" loader1 $v1

manifest $v2
sign "$t/other"
update
installed "a version.json signed by another key is refused" loader1 $v1

rm "$site/version.json.sig"
update
installed "a version.json without a signature is refused" loader1 $v1

cp "$t/loader0" "$site/plugins/$loader"
manifest $v0
sign "$t/key"
update
installed "an older signed loader is refused" loader1 $v1

cp "$t/loader2" "$site/plugins/$loader"
manifest $v2
sed "/\"$loader\": \"/d" "$site/version.json" >"$t/unlisted" && mv "$t/unlisted" "$site/version.json"
sign "$t/key"
update
installed "a loader version.json lists no hash for is refused" loader1 $v1

manifest $v2
sign "$t/key"
for _ in 1 2; do PATH="$t/bin:$t/nokeygen" "$home/sunbird" --update >/dev/null 2>&1 || true; done
installed "without ssh-keygen the loader is kept" loader1 $v1
[ "$(wc -l <"$t/notified")" -eq 1 ] || fail "a missing ssh-keygen is reported once"
echo "ok: a missing ssh-keygen is reported once"

update
installed "a newer signed loader installs" loader2 $v2

# A start stopped between the swap and the stamp left loader v2 stamped v0, so
# only the loader's own marker still says v2.
echo $v0 >"$home/version"
cp "$t/loader1" "$site/plugins/$loader"
manifest $v1
sign "$t/key"
update
installed "an older signed loader is refused when the stamp lags the loader" loader2 $v0
echo $v2 >"$home/version"

# Another start installs v4 while this one downloads v3.
cp "$t/loader3" "$site/plugins/$loader"
manifest $v3
sign "$t/key"
ON_FETCH="case \$1 in */$loader) cp '$t/loader4' '$home/libphoenix.so' && echo $v4 >'$home/version' ;; esac" \
   "$home/sunbird" --update >/dev/null 2>&1 || true
installed "a loader that became older during its download is not swapped in" loader4 $v4

# A reinstall fetches the loader again, and the installed one stays the floor.
cp "$t/loader1" "$site/plugins/$loader"
manifest $v1
sign "$t/key"
sh "$site/plugins/sunbird-linux.sh" "$t/discord" >/dev/null 2>&1 || true
installed "an older signed loader is refused on a reinstall" loader4 $v4
cp "$t/loader2" "$site/plugins/$loader"
cp "$t/loader2" "$home/libphoenix.so"
echo $v2 >"$home/version"

# An installer forged to match the listed CRC-32 but not the SHA-256.
cp "$site/plugins/sunbird-linux.sh" "$t/genuine.sh"
printf '#!/bin/sh\ntouch "%s/tampered"\n' "$t" >"$site/plugins/sunbird-linux.sh"
manifest $v2
sed "s/$(sha "$site/plugins/sunbird-linux.sh")/$(sha "$t/genuine.sh")/" "$site/version.json" >"$t/forged"
mv "$t/forged" "$site/version.json"
sign "$t/key"
before=$(cat "$home/installer.crc")
"$home/sunbird" >/dev/null 2>&1 || true
{ [ ! -e "$t/tampered" ] && [ "$(cat "$home/installer.crc")" = "$before" ] && [ -e "$t/discord.ran" ]; } ||
   fail "an installer that only matches the CRC-32 never runs"
echo "ok: an installer that only matches the CRC-32 never runs"

printf '# changed\n' | cat "$t/genuine.sh" - >"$site/plugins/sunbird-linux.sh"
manifest $v2
sign "$t/key"
"$home/sunbird" >/dev/null 2>&1 || true
[ "$(cat "$home/installer.crc")" = "$(crc "$site/plugins/sunbird-linux.sh")" ] ||
   fail "a signed new installer replaces the launcher"
echo "ok: a signed new installer replaces the launcher"
cp "$t/genuine.sh" "$site/plugins/sunbird-linux.sh"

# Prerelease serves its own signed version.json under prerelease/, and going
# back to stable installs stable's loader even though it is older.
mkdir -p "$site/prerelease/plugins"
cp "$t/loaderp" "$site/prerelease/plugins/$loader"
cp "$site/plugins/sunbird-linux.sh" "$site/prerelease/plugins/"
manifest $pre "$site/prerelease"
sign "$t/key" "$site/prerelease"
manifest $v2
sign "$t/key"
SUNBIRD_CHANNEL=prerelease "$home/sunbird" --update >/dev/null 2>&1 || true
installed "a signed prerelease loader installs" loaderp $pre
SUNBIRD_CHANNEL=stable "$home/sunbird" --update >/dev/null 2>&1 || true
installed "going back to stable installs its older loader" loader2 $v2

# A Discord build the newest loader no longer runs on gets the older loader
# the site keeps for it, at its root, if its hash is the one listed.
conf_dir=$XDG_DATA_HOME/discord-phoenix/sunbird
mkdir -p "$conf_dir" "$site/loaders/v0.7.1"
echo "$(stat -Lc '%s-%Y' "$t/discord") 0.1.0.2498" >"$conf_dir/discord-build"
kept_release=v0.7.1 kept_version=$v0 kept_file=$t/loader0
cp "$t/loader1" "$site/loaders/v0.7.1/$loader"
manifest $v2
sign "$t/key"
update
installed "a kept loader whose hash differs is refused" loader2 $v2
cp "$t/loader0" "$site/loaders/v0.7.1/$loader"
update
installed "the loader kept for an older Discord build installs" loader0 $v0
kept_release=
rm "$conf_dir/discord-build"
update
installed "a supported Discord build gets the newest loader again" loader2 $v2

# Prerelease's signed version.json and loader, served in place of stable's.
cp "$site/prerelease/version.json" "$site/version.json"
cp "$site/prerelease/version.json.sig" "$site/version.json.sig"
cp "$t/loaderp" "$site/plugins/$loader"
update
installed "the other channel's signed version.json is refused" loader2 $v2

# A start stopped between the swap and the stamp on the way back from
# prerelease left a prerelease stamp beside a stable loader.
echo $pre >"$home/version"
cp "$t/loader3" "$site/plugins/$loader"
manifest $v3
sign "$t/key"
update
installed "a prerelease stamp beside a stable loader is no floor" loader3 $v3
cp "$t/loader2" "$site/plugins/$loader"
manifest $v2
sign "$t/key"

# curl would read "localhost:" as a user name and fetch from site.test over plain http.
XDG_DATA_HOME=$t/userinfo SUNBIRD_SITE=http://localhost:@site.test \
   sh "$site/plugins/sunbird-linux.sh" "$t/discord" >/dev/null 2>&1 && fail "a site with a user name is refused"
echo "ok: a site with a user name is refused"

# A localhost test site serves no signature, but its hashes still count.
home=$t/local/sunbird
rm -f "$site/version.json.sig"
XDG_DATA_HOME=$t/local SUNBIRD_SITE=http://127.0.0.1:8000 \
   sh "$site/plugins/sunbird-linux.sh" "$t/discord" >/dev/null 2>&1 || fail "the localhost install runs"
installed "a localhost site needs no signature" loader2 $v2

sh -n "$repo/scripts/sunbird-macos.sh" || fail "sunbird-macos.sh parses"
echo "ok: sunbird-macos.sh parses"
