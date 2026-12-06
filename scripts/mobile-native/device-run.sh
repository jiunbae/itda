#!/bin/bash
# MobileSafari on the physical test phone against the fictional gateway (fixture.mjs).
#   bash scripts/mobile-native/device-run.sh <device-udid> <lan-ipv4> <team-id> [xcodebuild args] -- [test names]
# Run on the Mac the phone is cabled to, holding /tmp/testphone.lock, in its GUI session (the
# signing keychain). The phone and this Mac must share the Wi-Fi network. Each test gets a
# fresh fixture; check-receiver.mjs then checks what the fictional receiver got.
# Signing: automatic with an Xcode account, or a wildcard development profile that lists
# the phone: CODE_SIGN_STYLE=Manual CODE_SIGN_IDENTITY=<sha1> PROVISIONING_PROFILE_SPECIFIER=<name>.
set -euo pipefail
[ "$#" -ge 3 ] || { echo "usage: device-run.sh <udid> <lan-ipv4> <team-id> [xcodebuild args] -- [tests]" >&2; exit 64; }
udid="$1"; lan="$2"; team="$3"; shift 3
build=(); while [ "$#" -gt 0 ] && [ "$1" != -- ]; do build+=("$1"); shift; done; [ "$#" -gt 0 ] && shift
tests=("$@"); [ "${#tests[@]}" -gt 0 ] || tests=(testSecurityContextObservationOnly testPINErrorRecoveryAndExpiredSession \
  testNativeTouchAndSoftwareKey testKoreanKeyboard testReturningFromBackground testPINLockoutWaitAndRecovery)
src="$(cd -- "$(dirname -- "$0")" && pwd)"
out="$(mktemp -d /tmp/itda-mobile-device.XXXXXX)"
cp "$src/project-device.yml" "$out/project.yml"; cp -R "$src/Tests" "$out/Tests"
xcodegen generate --quiet --spec "$out/project.yml" --project "$out"
xcrun xcodebuild build-for-testing -quiet -project "$out/ItdaMobileSafariQA.xcodeproj" -scheme ItdaMobileSafariQA \
  -destination "id=$udid" -derivedDataPath "$out/DerivedData" DEVELOPMENT_TEAM="$team" ${build[@]+"${build[@]}"}
xctestrun=$(ls "$out"/DerivedData/Build/Products/*.xctestrun | head -1)
fixture=; trap '[ -n "$fixture" ] && kill $fixture 2>/dev/null || true' EXIT
failed=0
for t in "${tests[@]}"; do
  rm -f "$out/fixture.json"
  node "$src/device-fixture.mjs" "$lan" "$out/fixture.json" & fixture=$!
  for _ in $(seq 50); do [ -s "$out/fixture.json" ] && break; sleep 0.1; done
  if ! url=$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1])).url)' "$out/fixture.json" 2>/dev/null) ||
     ! token=$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1])).token)' "$out/fixture.json" 2>/dev/null); then
    echo "RESULT $t FAIL (the fixture did not start on $lan)"; failed=1
    kill $fixture 2>/dev/null || true; fixture=; continue
  fi
  # The phone has no passcode and sleeps with its screen off: opening Safari wakes it.
  xcrun devicectl device process launch --device "$udid" com.apple.mobilesafari >/dev/null 2>&1 || true
  status=0
  TEST_RUNNER_ITDA_QA_FIXTURE_URL="$url" TEST_RUNNER_ITDA_QA_CONTROL_TOKEN="$token" \
  xcrun xcodebuild test-without-building -xctestrun "$xctestrun" -destination "id=$udid" \
    -resultBundlePath "$out/$t.xcresult" -only-testing:"ItdaMobileSafariQA/ItdaMobileSafariTests/$t" > "$out/$t.log" 2>&1 || status=$?
  cat "$out/$t.log"
  # xcodebuild exits 0 for an XCTSkip: a skipped test checked nothing, so it is not a pass.
  if grep -q "Test Case .* skipped" "$out/$t.log"; then echo "BLOCKED $t: $(grep -o "Test skipped.*" "$out/$t.log" | head -1)"; status=1; fi
  curl -s -H "X-Itda-QA: $token" "${url}__qa/stats" > "$out/$t-stats.json" || true
  kill $fixture 2>/dev/null || true; wait $fixture 2>/dev/null || true; fixture=
  if [ "$status" = 0 ]; then node "$src/check-receiver.mjs" "$t" "$out/$t-stats.json" || status=1; fi
  echo "RESULT $t $([ "$status" = 0 ] && echo PASS || echo FAIL)"
  [ "$status" = 0 ] || failed=1
done
xcrun devicectl device process launch --device "$udid" com.apple.springboard >/dev/null 2>&1 || true
echo "Results: $out"
exit "$failed"
