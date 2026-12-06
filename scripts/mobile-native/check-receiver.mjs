// What the fictional receiver must have got after each device test (device-run.sh).
//   node check-receiver.mjs <test-name> <stats.json>   → exit 1 with the reason on a mismatch
import fs from 'node:fs';
const [test, file] = process.argv.slice(2);
const s = JSON.parse(fs.readFileSync(file, 'utf8'));
const fail = m => { console.log(`RECEIVER FAIL ${test}: ${m}`); process.exit(1); };
const eq = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const peers = s.peers || [];
if (peers.some(p => p.errors.length || p.cutTextMessages)) fail('receiver errors or clipboard traffic: ' + JSON.stringify(peers.map(p => p.errors)));
// ItdaMobileSafariTests.fraction of the 640×480 frame, within 4 framebuffer pixels.
const tx = (s.framebuffer.width - 1) * 0.61, ty = (s.framebuffer.height - 1) * 0.43;
const tapped = p => p.pointer.some((d, i) => d.mask === 1 && p.pointer[i + 1]?.mask === 0
  && d.x === p.pointer[i + 1].x && d.y === p.pointer[i + 1].y && Math.abs(d.x - tx) <= 4 && Math.abs(d.y - ty) <= 4);
const downs = p => p.keys.filter(k => k.down).map(k => k.key);
const hex = a => a.map(k => '0x' + k.toString(16));
const checks = {
  testPINErrorRecoveryAndExpiredSession: () => eq(s.loginStatuses, [401, 200, 200]) || fail('login statuses ' + s.loginStatuses),
  testPINLockoutWaitAndRecovery: () => eq(s.loginStatuses, [401, 401, 401, 401, 401, 429, 200]) || fail('login statuses ' + s.loginStatuses),
  testNativeTouchAndSoftwareKey: () => {
    if (peers.length !== 1) fail(`${peers.length} connections, expected 1`);
    if (!tapped(peers[0])) fail('no down→up at the tapped point: ' + JSON.stringify(peers[0].pointer.slice(-6)));
    if (!eq(downs(peers[0]), [97])) fail('keys ' + hex(downs(peers[0])));
  },
  testKoreanKeyboard: () => {
    // iOS Safari fires no composition events for the Korean keyboard: it replaces the
    // syllable being built (ㅎ → 하 → 한), which reaches the remote as Backspace + the new
    // syllable. What the remote ends up with must still be exactly "한글 ".
    const got = downs(peers.at(-1) || { keys: [] });
    const text = [];
    for (const k of got) k === 0xff08 ? text.pop() : text.push(String.fromCodePoint(k & 0xffffff));
    if (text.join('') !== '한글 ') fail(`remote text ${JSON.stringify(text.join(''))} from ${hex(got)}`);
    console.log(`Korean: ${got.length} key presses for 3 characters: ${hex(got)}`);
  },
  testReturningFromBackground: () => {
    if (!peers.some(p => !p.closed && tapped(p))) fail('no live connection got the tap after returning; connections: ' + peers.length);
    console.log(`connections over the test: ${peers.length}`);
  },
};
checks[test]?.();
console.log(`RECEIVER OK ${test}`);
