// Mac modifiers toward Itda's high-performance server: noVNC's Apple-convention keysyms for the
// physical keys go back to Super/Alt; every other key and code passes through unchanged.
import fs from 'node:fs';
import assert from 'node:assert/strict';
const source=fs.readFileSync(new URL('../web/viewer/interaction.js',import.meta.url));
const {hpKeysym,winKeysym,hpKeys}=await import('data:text/javascript;base64,'+source.toString('base64'));
// What the bundled noVNC sends on a Mac or iPad (Keyboard._handleKeyDown's Apple remap).
const novnc=fs.readFileSync(new URL('../web/viewer/novnc.min.js',import.meta.url),'utf8');
assert.match(novnc,/case ([\w$]+)\.XK_Super_L:s=\1\.XK_Alt_L;break;case \1\.XK_Super_R:s=\1\.XK_Super_L;break;case \1\.XK_Alt_L:s=\1\.XK_Mode_switch;break;case \1\.XK_Alt_R:s=\1\.XK_ISO_Level3_Shift/,
    'noVNC Apple modifier remap changed: review hpKeysym');
const Super_L=0xffeb,Super_R=0xffec,Alt_L=0xffe9,Alt_R=0xffea,Mode_switch=0xff7e,ISO_Level3_Shift=0xfe03,v=0x76;
assert.equal(hpKeysym(Alt_L,'MetaLeft'),Super_L,'⌘ left is Command');
assert.equal(hpKeysym(Super_L,'MetaRight'),Super_R,'⌘ right is Command');
assert.equal(hpKeysym(Mode_switch,'AltLeft'),Alt_L,'⌥ left is Option');
assert.equal(hpKeysym(ISO_Level3_Shift,'AltRight'),Alt_R,'⌥ right is Option');
// Windows/Linux browsers already send these as is; plain keys and toolbar chords (no code) too.
for(const [sym,code] of [[Super_L,'MetaLeft'],[Alt_L,'AltLeft'],[Alt_R,'AltRight'],[v,'KeyV'],[Super_L,null],[Alt_L,null],[Alt_L,undefined]])
    assert.equal(hpKeysym(sym,code),sym,`${sym.toString(16)} ${code}`);
// A ⌘ pressed before the mode was known is released as pressed (no Alt left down there).
const sent=[];let hp=false;const send=hpKeys((s,c,d)=>sent.push([s,c,d]),()=>hp?hpKeysym:null);
send(Alt_L,'MetaLeft',true);hp=true;send(v,'KeyV',true);send(v,'KeyV',false);send(Alt_L,'MetaLeft',false);
send(Alt_L,'MetaLeft',true);send(Alt_L,'MetaLeft',false);send(Mode_switch,'AltLeft');
assert.deepEqual(sent,[[Alt_L,'MetaLeft',true],[v,'KeyV',true],[v,'KeyV',false],[Alt_L,'MetaLeft',false],
    [Super_L,'MetaLeft',true],[Super_L,'MetaLeft',false],[Alt_L,'AltLeft',undefined]]);
// Toward a shared Windows PC. From a Mac: ⌘ is Super (Ctrl over there), left ⌥ Alt, right ⌥ its own.
for(const own of [false,true])for(const [sym,code,want] of [[Alt_L,'MetaLeft',Super_L],[Super_L,'MetaRight',Super_R],[Mode_switch,'AltLeft',Alt_L],
    [ISO_Level3_Shift,'AltRight',ISO_Level3_Shift],[v,'KeyV',v],[Alt_L,'AltLeft',Alt_L]])
    assert.equal(winKeysym(sym,code,own),want,`${sym.toString(16)} ${code} ${own}`);
// A real Windows key and the toolbar's ⊞ are the Windows key, where the PC knows it; else as before.
for(const [sym,code] of [[Super_L,'MetaLeft'],[Super_R,'MetaRight'],[Super_L,null],[Super_L,undefined]]){
    assert.equal(winKeysym(sym,code,true),sym+2);assert.equal(winKeysym(sym,code,false),sym);
}
// The toolbar's ⊞D, released as pressed even if the PC's answer comes in between.
const win=[];let own=false;const wsend=hpKeys((s,c,d)=>win.push([s,d]),()=>(s,c)=>winKeysym(s,c,own));
wsend(Super_L,null,true);own=true;wsend(Super_L,null,false);
wsend(Super_L,null,true);wsend(0x64,null,true);wsend(0x64,null,false);wsend(Super_L,null,false);
assert.deepEqual(win,[[Super_L,true],[Super_L,false],[Super_L+2,true],[0x64,true],[0x64,false],[Super_L+2,false]]);
console.log('hp mac modifier keysyms: ok');
