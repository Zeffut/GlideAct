#!/bin/sh
# Build the desktop app and sign it with a stable identity.
#
# A plain `cargo build` signs the binary "ad hoc": macOS then knows it by the
# hash of its bytes, so every build looks like another app and the Keychain
# asks again for the API keys. Signed with a certificate, the app keeps the
# same identity from one build to the next, and "Always Allow" sticks.
#
# Usage: scripts/build-desktop.sh [--release] [other cargo build options]
# Identity: $GLIDEACT_SIGN_IDENTITY, else the first "Apple Development" or
# "Developer ID Application" certificate of the login keychain.
set -e
cd "$(dirname "$0")/.."

profile=debug
for arg in "$@"; do
  [ "$arg" = "--release" ] && profile=release
done

(cd apps/desktop && npm run -s build)
cargo build -p glideact-desktop --features tauri/custom-protocol "$@"
bin="target/$profile/glideact"

identity="$GLIDEACT_SIGN_IDENTITY"
if [ -z "$identity" ]; then
  identity=$(security find-identity -v -p codesigning |
    awk '/"(Apple Development|Developer ID Application):/ { print $2; exit }')
fi
if [ -z "$identity" ]; then
  echo "No signing certificate found: $bin stays signed ad hoc, and macOS will" >&2
  echo "ask again for Keychain access after each build. Create one in Xcode" >&2
  echo "(Settings, Accounts, Manage Certificates) or set GLIDEACT_SIGN_IDENTITY." >&2
  exit 0
fi
codesign --force --sign "$identity" --identifier dev.glideact.app "$bin"
echo "Signed $bin"
