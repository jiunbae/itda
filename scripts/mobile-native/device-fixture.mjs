// Start the fictional gateway for the physical test phone.
//   node scripts/mobile-native/device-fixture.mjs <private-LAN-IPv4 | 127.0.0.1> <info.json>
// Writes {url, token} to info.json (mode 0600) and serves until SIGTERM/SIGINT.
// Nothing real is behind it: a fictional PIN (123456), one fictional host and a magenta
// 640×480 RFB receiver that records pointer and key events for the test to read.
import fs from 'node:fs';
import { createUnstartedFixture, isPrivateLanIPv4 } from './fixture.mjs';

const [host, out] = process.argv.slice(2);
if (!out || (host !== '127.0.0.1' && !isPrivateLanIPv4(host))) {
  console.error('usage: device-fixture.mjs <private-LAN-IPv4|127.0.0.1> <info.json>');
  process.exit(64);
}
const { server, controlToken } = createUnstartedFixture();
server.listen(0, host, () => {
  const url = `http://${host}:${server.address().port}/`;
  fs.writeFileSync(out, JSON.stringify({ url, token: controlToken }), { mode: 0o600 });
  console.log(`fixture ${url}`);
});
for (const sig of ['SIGTERM', 'SIGINT']) process.on(sig, () => { server.close(); process.exit(0); });
