// The released itda.exe in its real windows on a throwaway Windows (GitHub's), with a made-up desktop:
// settings kept from the version before, home, new connection, connecting, a drop, a silent computer.
//   node scripts/real/windows.mjs <old itda.exe> <new itda.exe> <out dir>
import fs from "node:fs"; import path from "node:path"; import { spawn, execFileSync } from "node:child_process";
import { fakeVnc } from "./fake-vnc.mjs"; import { chromium } from "playwright";
const [oldExe, newExe, out] = process.argv.slice(2).map((p) => path.resolve(p)); fs.mkdirSync(out, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms)), results = []; const ok = (n, c, d = "") => { results.push([n, !!c, d]); console.log(c ? "PASS" : "FAIL", n, d); };
const ps = (s) => execFileSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", s], { encoding: "utf8" }).trim();
const NATIVE = `Add-Type -AssemblyName System.Windows.Forms,System.Drawing; Add-Type 'using System;using System.Text;using System.Collections.Generic;using System.Runtime.InteropServices;public class N{public delegate bool CB(IntPtr h,IntPtr p);[DllImport("user32.dll")]public static extern bool EnumWindows(CB c,IntPtr p);[DllImport("user32.dll")]public static extern bool IsWindowVisible(IntPtr h);[DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern int GetWindowText(IntPtr h,StringBuilder s,int n);[DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern int GetClassName(IntPtr h,StringBuilder s,int n);[DllImport("user32.dll")]public static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);[StructLayout(LayoutKind.Sequential)]public struct R{public int l,t,r,b;}[DllImport("user32.dll")]public static extern bool GetWindowRect(IntPtr h,out R r);[DllImport("user32.dll")]public static extern bool SetProcessDPIAware();[DllImport("user32.dll")]public static extern bool SetCursorPos(int x,int y);[DllImport("user32.dll")]public static extern bool PostMessage(IntPtr h,uint m,IntPtr w,IntPtr l);public static string List(){var o=new List<string>();EnumWindows((h,p)=>{if(IsWindowVisible(h)){uint q;GetWindowThreadProcessId(h,out q);var c=new StringBuilder(200);var t=new StringBuilder(200);GetClassName(h,c,200);GetWindowText(h,t,200);R r;GetWindowRect(h,out r);o.Add(h+"|"+q+"|"+c+"|"+t+"|"+r.l+","+r.t+","+r.r+","+r.b);}return true;},IntPtr.Zero);return string.Join("\\n",o);}}'; [N]::SetProcessDPIAware()|Out-Null;`.replace(/\n/g, "");
const itdaPids = () => ps("(Get-Process itda -ErrorAction SilentlyContinue).Id -join ','").split(",").filter(Boolean);
const windows = () => { const p = itdaPids(); return ps(NATIVE + "[N]::List()").split(/\r?\n/).map((l) => l.split("|")).filter((w) => p.includes(w[1])).map(([h, pid, cls, title, r]) => ({ h, pid, cls, title, r: r.split(",").map(Number) })); };
const shot = (n) => ps(NATIVE + `$b=[System.Windows.Forms.SystemInformation]::VirtualScreen;$i=New-Object Drawing.Bitmap $b.Width,$b.Height;$g=[Drawing.Graphics]::FromImage($i);$g.CopyFromScreen($b.X,$b.Y,0,0,$i.Size);$i.Save('${path.join(out, n + ".png")}')`);
const move = (x, y) => ps(NATIVE + `[N]::SetCursorPos(${x - 3},${y})|Out-Null;Start-Sleep -Milliseconds 80;[N]::SetCursorPos(${x},${y})|Out-Null`);
const base = path.join(process.env.RUNNER_TEMP || process.env.TEMP, "itda-real"), data = path.join(base, "data"), cfg = path.join(data, "Itda"); fs.mkdirSync(cfg, { recursive: true });
const HOSTS = [{ id: "t1", name: "Studio", host: "127.0.0.1:15911", os: "linux", groups: ["Test group"], group: "Test group", favorite: true, opts: {} }, { id: "t2", name: "Old PC", host: "192.0.2.10", os: "windows", kind: "rdp", user: "tester", opts: {} }];
const SETTINGS = { onboarded: true, lang: "en", theme: "light", announce: false, auto_update: false, thumbnails: false, tray: false, toolbar: "auto", hotkey: "ctrl_shift", view: "list", mac_scroll: "fast", web: { on: false }, share: { on: false } };
fs.writeFileSync(path.join(cfg, "hosts.json"), JSON.stringify(HOSTS)); fs.writeFileSync(path.join(cfg, "settings.json"), JSON.stringify(SETTINGS));
const read = () => ({ hosts: JSON.parse(fs.readFileSync(path.join(cfg, "hosts.json"))), settings: JSON.parse(fs.readFileSync(path.join(cfg, "settings.json"))) });
const lost = (want, got, at = "") => Object.entries(want).flatMap(([k, v]) => v && typeof v === "object" ? lost(v, got?.[k] ?? {}, `${at}${k}.`) : got?.[k] === v ? [] : [`${at}${k}: ${v} -> ${got?.[k]}`]);
async function start(exe, port) {
  const app = spawn(exe, [], { env: { ...process.env, ITDA_DATA_DIR: data, ITDA_DEBUG_PORT: String(port) }, stdio: ["ignore", "inherit", "inherit"] });
  let b; for (let i = 0; !b; i++) { try { b = await chromium.connectOverCDP(`http://127.0.0.1:${port}`); } catch (e) { if (i > 60) throw e; await sleep(500); } }
  let page; for (let i = 0; !page && i < 60; i++) { page = b.contexts().flatMap((c) => c.pages())[0]; if (!page) await sleep(250); }
  await page.waitForFunction(() => document.body.innerText.includes("Studio"), null, { timeout: 20000 }); return { app, b, page };
}
async function stop({ app, b }) { await b.close().catch(() => {}); const w = windows().find((w) => w.cls === "itda_home"); ps(NATIVE + `[N]::PostMessage([IntPtr]${w.h},0x10,[IntPtr]::Zero,[IntPtr]::Zero)|Out-Null`); for (let i = 0; i < 40 && app.exitCode === null; i++) await sleep(250); ok("closing the window quits the app", app.exitCode === 0, `exit ${app.exitCode}`); }
const vnc = await fakeVnc(15911); let a;
try {
  a = await start(oldExe, 9331); await sleep(1500); shot("1-old-home"); await stop(a); const before = read();
  ok("the old version kept what was saved", !lost({ hosts: HOSTS, settings: SETTINGS }, before).length, lost({ hosts: HOSTS, settings: SETTINGS }, before).join("; "));
  a = await start(newExe, 9332); const { page } = a; await sleep(1500); shot("2-new-home");
  const after = read(), gone = lost(before, after); ok("1.0.49 keeps every saved device and setting of 1.0.48", !gone.length, gone.join("; "));
  ok("both saved devices are listed", await page.evaluate(() => ["Studio", "Old PC"].every((n) => document.body.innerText.includes(n))));
  await page.evaluate(() => go("settings")); await sleep(700); ok("settings page names version 1.0.49", await page.evaluate(() => document.body.innerText.includes("1.0.49"))); shot("3-new-settings"); await page.evaluate(() => go("home")).catch(() => {});
  const live = () => vnc.st.conns.size, session = () => windows().find((w) => w.cls !== "itda_home" && w.r[2] - w.r[0] > 300);
  await page.evaluate(() => { const h = hostById("t1"); (window.connect || window.connectHost)(h.id); }).catch((e) => console.log("connect()", e.message.split("\n")[0]));
  await sleep(1500); if (await page.locator("#p-user").count()) { await page.locator("#p-user").fill("alex").catch(() => {}); await page.locator("#p-pass").fill("test-only"); await page.getByRole("button", { name: "Connect", exact: true }).last().click(); }
  for (let i = 0; i < 40 && !vnc.st.updates; i++) await sleep(250); await sleep(2000); console.log(JSON.stringify(windows())); shot("4-connected");
  const w = session(); ok("a real connection window shows the remote screen", w && vnc.st.updates > 1, `${w?.cls} "${w?.title}" updates ${vnc.st.updates}`);
  if (w) {
    const mid = (w.r[0] + w.r[2]) >> 1; move(mid, w.r[1] + 300); await sleep(500); ok("the mouse reaches the remote computer", vnc.st.pointer > 0, `${vnc.st.pointer}`);
    for (const dy of [32, 34, 40]) { move(mid, w.r[1] + dy); await sleep(700); } await sleep(700); shot("5-toolbar"); console.log("with toolbar", JSON.stringify(windows())); move(mid, w.r[1] + 400); await sleep(3000); shot("6-toolbar-away");
    const g = vnc.st.greeted, u = vnc.st.updates; vnc.drop(); const t = Date.now(); while (Date.now() - t < 30000 && (vnc.st.greeted === g || vnc.st.updates < u + 3)) await sleep(200);
    ok("reconnects by itself after a drop, with the picture", vnc.st.greeted > g && vnc.st.updates >= u + 3, `${((Date.now() - t) / 1000).toFixed(1)} s`); await sleep(1000); shot("7-reconnected");
    vnc.st.mode = "silent"; vnc.drop(); await sleep(9000); shot("8-silent"); const g2 = vnc.st.greeted; vnc.st.mode = "ok"; vnc.drop(); const t2 = Date.now(); while (Date.now() - t2 < 45000 && vnc.st.greeted === g2) await sleep(200);
    ok("comes back once a frozen computer answers again", vnc.st.greeted > g2, `${((Date.now() - t2) / 1000).toFixed(1)} s`); await sleep(1500); shot("9-back"); ok("one connection only", live() <= 1, `${live()}`);
  }
  const end = read(); const left = lost({ hosts: HOSTS, settings: SETTINGS }, end); ok("saved devices and settings are still there after connecting", !left.length, left.join("; "));
} catch (e) { ok("the run itself", false, e.stack); try { shot("error"); } catch {} }
finally { for (const f of [path.join(process.env.TEMP, "itda.log"), path.join(data, "itda.log"), path.join(cfg, "itda.log")]) if (fs.existsSync(f)) fs.copyFileSync(f, path.join(out, "itda.log")); vnc.close(); fs.writeFileSync(path.join(out, "result.json"), JSON.stringify(results, null, 1)); }
const bad = results.filter((r) => !r[1]).length; console.log(`${results.length - bad} passed, ${bad} failed`); process.exit(bad ? 1 : 0);
