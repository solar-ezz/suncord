#!/bin/sh
# Installs Suncord for Desktop Phoenix on macOS: a Suncord app in
# /Applications (~/Applications for accounts that can't write there) that starts a re-signed copy of Discord Phoenix with the
# loader inserted. Discord's own app stays untouched, so its updates never undo
# Suncord, and the copy is rebuilt whenever Discord changes.
#
#   curl -fsSL https://solar-ezz.github.io/suncord/plugins/suncord-macos.sh | sh
#   curl -fsSL https://solar-ezz.github.io/suncord/plugins/suncord-macos.sh | sh -s -- "/path/to/Discord Development.app"
#   curl -fsSL https://solar-ezz.github.io/suncord/plugins/suncord-macos.sh | sh -s -- --uninstall
#   curl -fsSL https://solar-ezz.github.io/suncord/plugins/suncord-macos.sh | sh -s -- --channel prerelease
#
# The launcher runs a newer copy of this with --launcher-only, which rewrites
# Suncord.app where it is and keeps the loader it has.
#
# --channel stable|prerelease (or SUNCORD_CHANNEL) picks where Suncord updates
# from and saves it in launcher.conf, where Suncord's settings switch it too.
# Running this again with --channel stable is how a prerelease that won't
# start goes back.
#
# SUNCORD_SITE points it at a local server for testing.
#
# Phoenix is signed with the hardened runtime, which ignores
# DYLD_INSERT_LIBRARIES and refuses libraries Discord did not sign. The copy is
# signed ad hoc without it. Its restricted entitlements (keychain and app
# groups) can't come along, so the copy may ask you to log in once.
set -eu

site=${SUNCORD_SITE:-https://solar-ezz.github.io/suncord}
home="$HOME/Library/Application Support/Suncord"
launcher_only=
channel=${SUNCORD_CHANNEL:-}
while :; do
   case ${1:-} in
      --launcher-only) launcher_only=1 ;;
      --channel=*) channel=${1#--channel=} ;;
      --channel)
         channel=${2:-}
         [ $# -ge 2 ] && shift
         ;;
      *) break ;;
   esac
   shift
done
case $channel in
   '' | stable | prerelease) ;;
   *)
      echo "There is no Suncord channel named '$channel'. Use stable or prerelease." >&2
      exit 1
      ;;
esac
# /Applications is writable by admin accounts only. A refresh keeps Suncord.app
# where it is.
if [ -n "$launcher_only" ] && [ -d /Applications/Suncord.app ]; then
   app=/Applications/Suncord.app
elif [ -n "$launcher_only" ] && [ -d "$HOME/Applications/Suncord.app" ]; then
   app="$HOME/Applications/Suncord.app"
elif [ -w /Applications ]; then
   app=/Applications/Suncord.app
else
   app="$HOME/Applications/Suncord.app"
fi

if [ "${1:-}" = --uninstall ]; then
   # The login item Suncord's settings add (`crates/ui-desktop/src/macos.rs`).
   rm -rf "$home" /Applications/Suncord.app "$HOME/Applications/Suncord.app" \
      "$HOME/Library/LaunchAgents/tools.suncord.launcher.plist"
   echo "Suncord is uninstalled. Discord itself was not changed."
   exit 0
fi

if [ "$(uname -s)" != Darwin ]; then
   echo "This installer is for macOS." >&2
   exit 1
fi

# What the site serves is loaded into Discord, so only https, or plain http to
# this machine for testing.
case $site in
   https://*) proto='=https' ;;
   http://127.0.0.1 | http://127.0.0.1[:/]* | http://localhost | http://localhost[:/]*) proto='=http' ;;
   *)
      echo "SUNCORD_SITE must be https:// or a localhost server, not $site" >&2
      exit 1
      ;;
esac

# DYLD_INSERT_LIBRARIES splits on colons, and the launcher quotes the rest.
case $home in
   *[:\"\$\`\\\']*)
      echo "Suncord can't be installed under $home: it has a colon or quote." >&2
      exit 1
      ;;
esac

# Builds up to 0.1.0.2498 are com.discord.DesktopGpui. Package 2.0.2 took
# Electron Discord's ids (com.hnc.DiscordDevelopment and its siblings), as
# does Discord's bootstrap-only installer app.
is_phoenix() {
   [ -f "$1/Contents/Info.plist" ] || return 1
   [ -d "$1/Contents/Frameworks/Electron Framework.framework" ] && return 1
   [ -f "$1/Contents/Helpers/updater_bootstrap" ] && return 1
   case $(/usr/bin/plutil -extract CFBundleIdentifier raw "$1/Contents/Info.plist" 2>/dev/null) in
      com.discord.DesktopGpui | com.hnc.Discord*) return 0 ;;
   esac
   return 1
}

script="curl -fsSL $site/plugins/suncord-macos.sh | sh -s --"
discord=${1:-}
if [ -n "$discord" ] && ! is_phoenix "$discord"; then
   echo "$discord is not Discord Phoenix. Pass the path of Discord Phoenix's app:" >&2
   echo "  $script \"/Applications/Discord Development.app\"" >&2
   exit 1
fi
if [ -z "$discord" ]; then
   # Discord's in-app installer puts its versioned bundles in Application
   # Support, where discovery must also work without a Spotlight index.
   found=$(
      {
         for dir in /Applications "$HOME/Applications" "$HOME/Applications/Discord Phoenix"; do
            for name in "Discord Phoenix" Discord "Discord PTB" "Discord Canary" "Discord Development"; do
               echo "$dir/$name.app"
            done
         done
         for root in "${DISCORD_USER_DATA_DIR:-}" "$HOME/Library/Application Support"; do
            [ -n "$root" ] || continue
            for channel_dir in discord discordcanary discordptb discorddevelopment; do
               for build in "$root/$channel_dir"/phoenix-[0-9]*.[0-9]*.[0-9]*; do
                  case ${build##*/phoenix-} in *[!0-9.]* | *.*.*.*) continue ;; esac
                  printf '%s\n' "$build"/*.app
               done
            done
         done
         /usr/bin/mdfind "kMDItemCFBundleIdentifier == 'com.discord.DesktopGpui' || kMDItemCFBundleIdentifier == 'com.hnc.Discord*'"
      } 2>/dev/null | while IFS= read -r path; do
         # Not Suncord's own copy.
         [ "${path#"$home"/}" = "$path" ] || continue
         if is_phoenix "$path"; then
            (cd "$path" && pwd -P)
         fi
      done | awk '!seen[$0]++'
   )
   count=$(printf '%s' "$found" | grep -c '' || true)
   pick=1
   # stdin is this script under `curl | sh`, so keys come from the terminal,
   # as in install-discord.sh's menu. Without one, the first is taken.
   if [ "$count" -gt 1 ] && true 2>/dev/null 3<>/dev/tty; then
      exec 3<>/dev/tty
      echo "Found $count Discord Phoenix installs (arrows to move, Enter to use one):"
      labels=$(printf '%s\n' "$found" | while IFS= read -r path; do
         version=$(/usr/bin/plutil -extract CFBundleShortVersionString raw "$path/Contents/Info.plist" 2>/dev/null || true)
         echo "${version:+$version  }$path"
      done)
      tty_mode=$(stty -g <&3)
      # Keys typed meanwhile are dropped instead of landing on the prompt.
      restore() {
         stty min 0 time 0 <&3
         dd bs=4096 count=1 <&3 >/dev/null 2>&1
         stty "$tty_mode" <&3
         printf '\033[?25h' >&3
      }
      trap restore EXIT
      trap 'exit 130' INT TERM
      stty -icanon -echo min 1 <&3
      esc=$(printf '\033')
      printf '\033[?25l' >&3
      while :; do
         printf '%s\n' "$labels" | awk -v c="$pick" '{
            printf (NR == c ? "\033[1;36m> %s\033[0m" : "  %s"), $0; printf "\033[K\n"
         }' >&3
         key=$(dd bs=1 count=1 <&3 2>/dev/null)
         case $key in
            "$esc") key=$(dd bs=1 count=2 <&3 2>/dev/null) ;;
         esac
         case $key in
            '') break ;;
            '[A' | OA | k) [ "$pick" -gt 1 ] && pick=$((pick - 1)) || : ;;
            '[B' | OB | j) [ "$pick" -lt "$count" ] && pick=$((pick + 1)) || : ;;
            q) exit 1 ;;
         esac
         printf '\033[%dA' "$count" >&3
      done
      restore
      trap - EXIT INT TERM
      exec 3<&-
   fi
   discord=$(printf '%s\n' "$found" | sed -n "${pick}p")
fi
if [ -z "$discord" ]; then
   cat >&2 <<EOF
Couldn't find Discord Phoenix in /Applications, ~/Applications, Discord's data folders or Spotlight.

Install Discord Phoenix, then run this again, with its path if it lives
somewhere else:
  $script "/path/to/Discord Development.app"
EOF
   exit 1
fi
discord=$(cd "$discord" && pwd -P)
echo "Using Discord Phoenix at $discord"

# Single-quotes a value for the generated launcher.
q() { printf "'%s'" "$(printf %s "$1" | sed "s/'/'\\\\''/g")"; }

# An earlier install may have used the other folder.
for other in /Applications/Suncord.app "$HOME/Applications/Suncord.app"; do
   [ -n "$launcher_only" ] || [ "$other" = "$app" ] || rm -rf "$other"
done
mkdir -p "$home" "$app/Contents/MacOS" "$app/Contents/Resources"

# The launcher brings the loader up to the site's version and the copy up to
# Discord's before each start, and keeps what it has when offline. Each run
# downloads and copies to its own name, so two starts at once never use a
# half-written file. It is written beside and renamed into place, since a
# running launcher may be what rewrites it.
cat >"$app/Contents/MacOS/suncord.new" <<EOF
#!/bin/sh
home=$(q "$home")
site=$(q "$site")
discord=$(q "$discord")
app=$(q "$app")
copy="\$home/Suncord.app"
# Package 2.0.2 renamed the executable to "Discord Development".
exe=\$(/usr/bin/plutil -extract CFBundleExecutable raw "\$discord/Contents/Info.plist" 2>/dev/null || echo Discord)
# Intel Macs, and Apple silicon running Discord's Intel build under Rosetta,
# load the x86_64 loader. Launch Services runs this script under Rosetta when
# it is installed, where uname says x86_64, so ask the hardware.
arch=arm64
case \$(/usr/bin/file -b "\$discord/Contents/MacOS/\$exe" 2>/dev/null) in
   *arm64*) ;;
   *x86_64*) arch=x86_64 ;;
esac
[ "\$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] || arch=x86_64
loader_fits() { /usr/bin/file -b "\$home/libphoenix.dylib" 2>/dev/null | grep -q "\$arch"; }
# Bumped when the copy's branding changes, so existing copies are rebuilt.
brand=4
fetch() { /usr/bin/curl -fsSL --proto $proto --proto-redir =https "\$@" 2>/dev/null; }
# CRC-32 as version.json lists it: gzip's trailer holds it, little-endian.
crc32() { gzip -c <"\$1" | tail -c8 | od -An -N4 -tu4 | tr -d ' \\n'; }
# "<release> <version> <crc>" of the loader version.json's discord_loaders
# keeps for Discord build \$1 on platform \$2, the last release that ran on a
# build the newest no longer does. The map comes last in version.json and
# pretty-printed (web/tools/bundle-plugins.ts), one key per line.
mapped() {
   printf '%s\n' "\$manifest" | /usr/bin/awk -v build="\"\$1\":" -v key="\"\$2\":" '
      { line = \$0; gsub(/[ \t\r]/, "", line) }
      !map { if (line == "\"discord_loaders\":{") { map = 1; depth = 1 }; next }
      {
         if (depth == 1 && index(line, build) == 1) entry = 1
         if (entry && depth == 2 && index(line, "\"release\":\"") == 1) { release = substr(line, 12); sub(/".*/, "", release) }
         if (entry && depth == 2 && index(line, "\"version\":\"") == 1) { version = substr(line, 12); sub(/".*/, "", version) }
         if (entry && depth == 3 && index(line, key) == 1) { crc = substr(line, length(key) + 1); sub(/[^0-9].*/, "", crc) }
         depth += gsub(/[{]/, "", line) - gsub(/[}]/, "", line)
         if ((entry && depth == 1) || depth <= 0) exit
      }
      END { if (release != "" && version != "" && crc != "") print release, version, crc }'
}
# A bundle's build as Suncord's runtime reads it: the release and build
# number, or the build alone once it carries the release (2.0.100825).
bundle_build() {
   short=\$(/usr/bin/plutil -extract CFBundleShortVersionString raw "\$1/Contents/Info.plist" 2>/dev/null) &&
      number=\$(/usr/bin/plutil -extract CFBundleVersion raw "\$1/Contents/Info.plist" 2>/dev/null) || return 0
   case \$number in
      *.*) echo "\$number" ;;
      *) echo "\$short.\$number" ;;
   esac
}
bundle_version() { /usr/bin/plutil -extract CFBundleVersion raw "\$1/Contents/Info.plist" 2>/dev/null; }
version_gt() {
   [ -n "\$1" ] && [ -n "\$2" ] && /usr/bin/awk -v a="\$1" -v b="\$2" 'BEGIN {
      na = split(a, pa, "."); nb = split(b, pb, ".");
      n = (na > nb) ? na : nb;
      for (i = 1; i <= n; i++) {
         va = pa[i] + 0; vb = pb[i] + 0;
         if (va != vb) exit (va > vb) ? 0 : 1;
      }
      exit 1;
   }'
}
fail() {
   /usr/bin/osascript -e 'on run argv' -e 'display alert "Suncord" message (item 1 of argv)' \\
      -e 'end run' -- "\$1" >/dev/null 2>&1
   echo "\$1" >&2
   exit 1
}

# Suncord's settings write this into the runtime's home; a loader that is
# already here is kept when they turn updates off. --update always checks.
conf="\${LIBDISCORD_DATA_DIR:-\$HOME/Library/Application Support/libdiscord}/suncord/launcher.conf"
# The update channel is launcher.conf's, or SUNCORD_CHANNEL's (the installer's
# --channel), which is saved there for Suncord's settings and later starts. It
# is unset after, so a restart follows a switch made in the settings since.
channel=\$(sed -n 's/^ *channel *= *//p' "\$conf" 2>/dev/null | tail -n 1 | tr -d ' \\r')
[ "\$channel" = prerelease ] || channel=stable
case \${SUNCORD_CHANNEL:-} in
   '') ;;
   stable | prerelease)
      if [ "\$SUNCORD_CHANNEL" != "\$channel" ]; then
         mkdir -p "\${conf%/*}" &&
            { grep -v '^ *channel *=' "\$conf" 2>/dev/null; echo "channel=\$SUNCORD_CHANNEL"; } >"\$conf.\$\$" &&
            mv -f "\$conf.\$\$" "\$conf"
      fi
      channel=\$SUNCORD_CHANNEL
      ;;
   *) echo "Ignoring SUNCORD_CHANNEL=\$SUNCORD_CHANNEL, which is neither stable nor prerelease." >&2 ;;
esac
unset SUNCORD_CHANNEL
base=\$site
[ "\$channel" = prerelease ] && base=\$site/prerelease
# Prerelease loaders carry -pre. in their version, so a loader from the other
# channel is replaced even with updates off.
case \$(cat "\$home/version" 2>/dev/null) in
   *-pre.*) have=prerelease ;;
   *) have=stable ;;
esac
manifest= version=
if [ "\${1:-}" = --update ] || ! loader_fits || [ "\$have" != "\$channel" ] ||
   ! grep -qx 'auto_update=false' "\$conf" 2>/dev/null; then
   manifest=\$(fetch --max-time 5 "\$base/version.json")
   version=\$(printf '%s\\n' "\$manifest" | sed -n 's/.*"loader": *"\([^"]*\)".*/\1/p')
fi
# A changed installer on the site rewrites this launcher, and the new one
# carries on with this start. Any failure keeps this one.
crc=\$(printf '%s\\n' "\$manifest" | sed -n 's/.*"suncord-macos.sh": *\([0-9]*\).*/\1/p')
if [ -n "\$crc" ] && [ "\${1:-}" != --update ] && [ -z "\${SUNCORD_SELF_UPDATED:-}" ] &&
   ! grep -qx 'auto_update=false' "\$conf" 2>/dev/null &&
   [ -w "\$app/Contents" ] && [ -w "\$app/Contents/MacOS" ] &&
   [ "\$crc" != "\$(cat "\$home/installer.crc" 2>/dev/null)" ]; then
   tmp=\$(mktemp "\$home/installer.XXXXXX")
   if fetch --max-time 30 -o "\$tmp" "\$base/plugins/suncord-macos.sh" &&
      [ "\$(head -c 9 "\$tmp")" = '#!/bin/sh' ] && [ "\$(crc32 "\$tmp")" = "\$crc" ] &&
      SUNCORD_SITE=\$site sh "\$tmp" --launcher-only "\$discord" >/dev/null 2>&1; then
      rm -f "\$tmp"
      exec env SUNCORD_SELF_UPDATED=1 "\$app/Contents/MacOS/suncord" "\$@"
   fi
   rm -f "\$tmp"
fi
unset SUNCORD_SELF_UPDATED
# The Discord build this start runs: the copy, when Discord's updater left a
# newer build in it than Discord Phoenix has (the rebuild below keeps it), else
# Discord Phoenix's. One the newest loader no longer runs on gets the last
# loader that did, which the site keeps at its root for every channel.
build=\$(bundle_build "\$discord")
if [ -d "\$copy" ] && version_gt "\$(bundle_version "\$copy")" "\$(bundle_version "\$discord")"; then
   build=\$(bundle_build "\$copy")
fi
case \$build in *[!0-9.]* | .* | *.) build= ;; esac
from=\$base/plugins/libphoenix-macos-\$arch.dylib
want=\$(printf '%s\\n' "\$manifest" | sed -n "s/.*\"libphoenix-macos-\$arch.dylib\": *\([0-9]*\).*/\1/p")
old=
[ -n "\$build" ] && [ -n "\$version" ] && old=\$(mapped "\$build" "macos-\$arch")
case \$old in
   v[0-9]*' '*' '[0-9]*)
      release=\${old%% *} rest=\${old#* }
      case \$release\${rest%% *} in
         *[!A-Za-z0-9.-]*) ;;
         *)
            version=\${rest%% *} want=\${rest#* }
            from=\$site/loaders/\$release/libphoenix-macos-\$arch.dylib
            ;;
      esac
      ;;
esac
if [ -n "\$version" ] && { ! loader_fits || [ "\$version" != "\$(cat "\$home/version" 2>/dev/null)" ]; }; then
   # dyld refuses to start Discord when the inserted library isn't one, so a
   # captive portal's page must never replace it.
   tmp=\$(mktemp "\$home/libphoenix.dylib.XXXXXX")
   if fetch --max-time 60 -o "\$tmp" "\$from" &&
      [ -n "\$want" ] && [ "\$(crc32 "\$tmp")" = "\$want" ]; then
      mv "\$tmp" "\$home/libphoenix.dylib"
      echo "\$version" >"\$home/version"
   else
      rm -f "\$tmp"
   fi
fi
[ "\${1:-}" = --update ] && exit 0
[ -d "\$discord" ] || fail "Discord Phoenix is gone from \$discord. Run the Suncord installer again."

# Rebuilt when Discord's executable changed, or when the copy lost its ad hoc
# signature, which Discord's updater would put back. An update the updater
# installed into the copy is newer than Discord Phoenix, so it is kept.
needs_rebuild() {
   [ "\$stamp" != "\$(cat "\$home/stamp" 2>/dev/null)" ] ||
      ! /usr/bin/codesign -dv "\$copy" 2>&1 | grep -q 'Signature=adhoc'
}
stamp="\$(/usr/bin/stat -f '%m %z' "\$discord/Contents/MacOS/\$exe") brand \$brand"
if needs_rebuild; then
   lock="\$home/rebuild.lock"
   locked=
   for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
      if mkdir "\$lock" 2>/dev/null; then
         locked=1
         trap 'rm -rf "\$lock"' EXIT INT TERM
         break
      fi
      # A launcher killed mid-rebuild never removes its lock.
      if [ -n "\$(/usr/bin/find "\$lock" -maxdepth 0 -mmin +5 2>/dev/null)" ]; then
         rm -rf "\$lock"
         continue
      fi
      sleep 0.5
   done
   if [ -n "\$locked" ] && needs_rebuild; then
      source=\$discord
      if [ -d "\$copy" ] && version_gt "\$(bundle_version "\$copy")" "\$(bundle_version "\$discord")"; then
         source=\$copy
      fi
      tmp=\$(mktemp -d "\$home/Suncord.XXXXXX")
      new="\$tmp/Suncord.app"
      # A clone on APFS, so the copy takes no space until Discord updates.
      if ! /bin/cp -cR "\$source" "\$new" 2>/dev/null; then
         rm -rf "\$new"
         /usr/bin/ditto "\$source" "\$new" || { rm -rf "\$tmp"; fail "Couldn't copy Discord Phoenix."; }
      fi
      /usr/bin/xattr -cr "\$new"
      # Named and drawn as Suncord in the Dock, the app switcher and the menu
      # bar. The bundle id stays Discord's, which its data and login go by. The
      # asset catalog's icon outranks CFBundleIconFile, so its name goes.
      plist="\$new/Contents/Info.plist"
      /usr/bin/plutil -replace CFBundleName -string Suncord "\$plist" &&
         /usr/bin/plutil -replace CFBundleDisplayName -string Suncord "\$plist" &&
         { /usr/bin/plutil -extract LSEnvironment xml1 -o - "\$plist" >/dev/null 2>&1 ||
            /usr/bin/plutil -insert LSEnvironment -xml '<dict/>' "\$plist"; } &&
         /usr/bin/plutil -replace LSEnvironment.DYLD_INSERT_LIBRARIES -string "\$home/libphoenix.dylib" "\$plist" &&
         /usr/bin/plutil -replace LSEnvironment.SUNCORD -string $(q "$app") "\$plist" ||
         { rm -rf "\$tmp"; fail "Couldn't configure Suncord's Info.plist."; }
      if [ -f "\$home/Suncord.icns" ]; then
         cp "\$home/Suncord.icns" "\$new/Contents/Resources/Suncord.icns"
         /usr/bin/plutil -remove CFBundleIconName "\$plist" 2>/dev/null || true
         /usr/bin/plutil -replace CFBundleIconFile -string Suncord "\$plist"
      fi
      # Ad hoc, without the hardened runtime or Discord's entitlements; the
      # helpers and frameworks inside keep Discord's own signatures.
      if ! /usr/bin/codesign --force --sign - "\$new" >/dev/null 2>&1; then
         rm -rf "\$tmp"
         fail "Couldn't sign the copy of Discord Phoenix."
      fi
      rm -rf "\$copy" "\$home/Discord.app"
      mv "\$new" "\$copy"
      rmdir "\$tmp"
      echo "\$stamp" >"\$home/stamp"
      # The Dock and Finder cache icons by path until told the bundle changed.
      /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "\$copy" 2>/dev/null || true
   fi
   if [ -n "\$locked" ]; then
      rm -rf "\$lock"
      trap - EXIT INT TERM
   fi
fi

[ -f "\$home/libphoenix.dylib" ] ||
   fail "Suncord hasn't been downloaded yet. Check your connection and open Suncord again."

# A second Discord hands off to the running one and exits, so one running
# without Suncord, Discord Phoenix itself or the copy, is quit first. One that
# has Suncord is brought forward by open.
pids= suncord=
for pid in \$(/bin/ps -axo pid=,comm= | /usr/bin/awk \
   -v phoenix="\$discord/Contents/MacOS/\$exe" -v copy="\$copy/Contents/MacOS/\$exe" \
   '{ pid = \$1; sub(/^ *[0-9]+ /, ""); if (\$0 == phoenix || \$0 == copy) print pid }'); do
   pids="\$pids \$pid"
   /usr/sbin/lsof -p "\$pid" 2>/dev/null | grep -q libphoenix && suncord=1
done
if [ -n "\$pids" ] && [ -z "\$suncord" ]; then
   kill \$pids 2>/dev/null
   for _ in 1 2 3 4 5 6 7 8 9 10; do
      alive=
      for pid in \$pids; do kill -0 "\$pid" 2>/dev/null && alive=1; done
      [ -z "\$alive" ] && break
      sleep 0.5
   done
fi
exec /usr/bin/open -a "\$copy" --args "\$@"
EOF
chmod +x "$app/Contents/MacOS/suncord.new"
mv -f "$app/Contents/MacOS/suncord.new" "$app/Contents/MacOS/suncord"
# The launcher compares this with the site's installer to know when to
# replace itself. A piped install has no file to hash, so its first start
# fetches the installer once.
if [ "${0#*/}" != "$0" ] && [ -f "$0" ]; then
   gzip -c <"$0" | tail -c8 | od -An -N4 -tu4 | tr -d ' \n' >"$home/installer.crc"
else
   rm -f "$home/installer.crc"
fi

# Suncord's mark, the dashboard's sun, drawn with AppKit so no image ships.
make_icon() {
   work=$(mktemp -d)
   /usr/bin/osascript -l JavaScript - "$work/icon.png" >/dev/null 2>&1 <<'JS' || { rm -rf "$work"; return 1; }
function run(argv) {
   ObjC.import('AppKit');
   const size = 1024, center = size / 2, unit = (size / 32) * 0.86;
   const rep = $.NSBitmapImageRep.alloc.initWithBitmapDataPlanesPixelsWidePixelsHighBitsPerSampleSamplesPerPixelHasAlphaIsPlanarColorSpaceNameBytesPerRowBitsPerPixel(
      null, size, size, 8, 4, true, false, $.NSDeviceRGBColorSpace, 0, 0);
   $.NSGraphicsContext.saveGraphicsState;
   $.NSGraphicsContext.setCurrentContext($.NSGraphicsContext.graphicsContextWithBitmapImageRep(rep));
   [[14, 0x1e1f22], [12, 0xf59e0b], [5, 0xfff3b0]].forEach(([r, rgb]) => {
      $.NSColor.colorWithSRGBRedGreenBlueAlpha((rgb >> 16 & 255) / 255, (rgb >> 8 & 255) / 255, (rgb & 255) / 255, 1).setFill;
      $.NSBezierPath.bezierPathWithOvalInRect($.NSMakeRect(center - r * unit, center - r * unit, 2 * r * unit, 2 * r * unit)).fill;
   });
   $.NSGraphicsContext.restoreGraphicsState;
   rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $()).writeToFileAtomically(argv[0], true);
}
JS
   mkdir "$work/Suncord.iconset"
   for size in 16 32 128 256 512; do
      /usr/bin/sips -z $size $size "$work/icon.png" --out "$work/Suncord.iconset/icon_${size}x${size}.png" >/dev/null &&
         /usr/bin/sips -z $((size * 2)) $((size * 2)) "$work/icon.png" \
            --out "$work/Suncord.iconset/icon_${size}x${size}@2x.png" >/dev/null || { rm -rf "$work"; return 1; }
   done
   /usr/bin/iconutil -c icns "$work/Suncord.iconset" -o "$1"
   status=$?
   rm -rf "$work"
   return $status
}
# A refresh reuses the icon drawn at install.
if [ -n "$launcher_only" ] && [ -f "$home/Suncord.icns" ]; then
   cp "$home/Suncord.icns" "$app/Contents/Resources/Suncord.icns"
elif make_icon "$home/Suncord.icns"; then
   cp "$home/Suncord.icns" "$app/Contents/Resources/Suncord.icns"
else
   echo "Couldn't draw Suncord's icon; it keeps a plain one." >&2
fi
cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
   <key>CFBundleExecutable</key><string>suncord</string>
   <key>CFBundleIdentifier</key><string>tools.suncord.launcher</string>
   <key>CFBundleName</key><string>Suncord</string>
   <key>CFBundleDisplayName</key><string>Suncord</string>
   <key>CFBundleIconFile</key><string>Suncord</string>
   <key>CFBundlePackageType</key><string>APPL</string>
   <key>CFBundleShortVersionString</key><string>1.0</string>
   <key>LSMinimumSystemVersion</key><string>13.0</string>
   <key>LSUIElement</key><true/>
   <key>LSArchitecturePriority</key><array><string>arm64</string><string>x86_64</string></array>
</dict>
</plist>
EOF
/usr/bin/codesign --force --sign - "$app" >/dev/null 2>&1 || true
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$app" 2>/dev/null || true

if [ -n "$launcher_only" ] && [ -f "$home/libphoenix.dylib" ]; then
   echo "Suncord's launcher is refreshed."
   exit 0
fi
# First download now, so a missing network shows up here rather than as a
# Discord without Suncord.
echo "Downloading Suncord${channel:+ ($channel)}..."
rm -f "$home/version"
SUNCORD_CHANNEL=$channel "$app/Contents/MacOS/suncord" --update
if [ -f "$home/libphoenix.dylib" ]; then
   echo "Suncord is installed at $app. Quit Discord, then open Suncord from there or Spotlight."
else
   echo "Installed, but downloading Suncord failed. It will retry each time you open it." >&2
fi
echo "It runs a copy of Discord Phoenix from $discord: if you move that app, run this again."
