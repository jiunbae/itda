// RFB has discrete wheel clicks, not macOS pixel/gesture scrolling. Keep fractional
// deltas, but send every event as one packet without timers or a delayed input queue.
export class WheelInput {
    constructor() { this.reset(); }
    reset() { this.x=0; this.y=0; this.at=0; }
    clicks(e, mac, speed='fast', height=800) {
        const now=performance.now();
        if(now-this.at>180)this.x=this.y=0;
        this.at=now;
        if(e.ctrlKey){this.x=this.y=0;return [];}
        const step=mac ? 20/({normal:1,fast:2,faster:3}[speed]||2) : 50;
        const unit=e.deltaMode===1?16:e.deltaMode===2?height:1;
        const clicks=[];
        for(const [axis,d,back,forward]of [['y',e.deltaY,8,16],['x',e.deltaX,32,64]]) {
            if(!Number.isFinite(d)||!d)continue;
            if(Math.sign(d)!==Math.sign(this[axis]))this[axis]=0;
            this[axis]+=d*unit;
            const n=Math.min(40,Math.trunc(Math.abs(this[axis])/step));
            // Discard an oversized event's excess whole clicks: no seconds-long tail.
            this[axis]=Math.sign(this[axis])*(Math.abs(this[axis])%step);
            for(let i=0;i<n;i++)clicks.push(d<0?back:forward);
        }
        return clicks;
    }
}

export const macHost = h => !!h && !h.this && h.kind!=='rdp' && ['mac','macos'].includes(h.os||'mac');
// On a Mac or iPad noVNC sends ⌘ as Alt and ⌥ as Mode_switch, the way Apple's Screen Sharing
// reads them. Itda's high-performance server takes keysyms as they are (⌘ Super, ⌥ Alt), so
// ⌘V arrived as ⌥V ('√'). Matched on the physical key, so a release undoes its own press.
const HP_MODIFIERS = {MetaLeft:[0xffe9,0xffeb], MetaRight:[0xffeb,0xffec], AltLeft:[0xff7e,0xffe9], AltRight:[0xfe03,0xffea]};
export const hpKeysym = (sym, code) => HP_MODIFIERS[code]?.[0] === sym ? HP_MODIFIERS[code][1] : sym;
// Toward a Windows PC shared by Itda: a Mac's ⌘ goes as Super (that PC makes it Ctrl, if set so)
// and its left ⌥ as Alt; the right ⌥ stays free to type characters, like AltGr. With `own` the PC
// takes the Windows key as itself: a real one, or the toolbar's ⊞, isn't ⌘ and must not turn into
// Ctrl (⊞D would be Ctrl+D, which deletes a file).
export const winKeysym = (sym, code, own) => {
    const mac = code === 'AltRight' ? sym : hpKeysym(sym, code);
    return mac === sym && own && (sym === 0xffeb || sym === 0xffec) ? sym + 2 : mac;
};
// A connection's sendKey, mapped by `map()`'s function while it gives one. A modifier is released as it was pressed,
// even if the mode became known while it was held (else the server keeps Alt down).
export function hpKeys(send, map) {
    const held = new Map();
    return (sym, code, down) => {
        const win = sym === 0xffeb || sym === 0xffec;
        if (!(code in HP_MODIFIERS) && !win) return send(sym, code, down);
        const key = code || sym;
        let out;
        if (down === false && held.has(key)) { out = held.get(key); held.delete(key); }
        else { out = map()?.(sym, code) ?? sym; if (down) held.set(key, out); }
        return send(out, code, down);
    };
}
// [id, label's message ID (web/i18n.js), default shortcut, its keys, macOS symbolic hotkey number]
export const macActions = [
    ['mission','viewer.mac.mission','⌃ ↑',[0xffe3,0xff52],32],
    ['expose','viewer.mac.expose','⌃ ↓',[0xffe3,0xff54],33],
    ['desktop','viewer.mac.desktop','F11',[0xffc8],36],
    ['space-left','viewer.mac.spaceLeft','⌃ ←',[0xffe3,0xff51],79],
    ['space-right','viewer.mac.spaceRight','⌃ →',[0xffe3,0xff53],81],
    ['spotlight','viewer.keys.spotlight','⌘ Space',[0xffeb,0x20],64],
];
// Itda's high-performance server takes an action as one of its own keysyms (a range no
// keyboard sends) and uses that Mac's shortcut for it, which may not be the default one.
export const ACTION_KEYSYM = 0x11000000;
export function sendChord(rfb, keys, send=(k,down)=>rfb.sendKey(k,null,down)) {
    keys.forEach(k=>send(k,true));
    [...keys].reverse().forEach(k=>send(k,false));
}
export function sendMacAction(action, hp, send) {
    sendChord(null, hp ? [ACTION_KEYSYM + action[4]] : action[3], send);
}
export function macMenu() {
    return `<h3>${T('viewer.mac.title')}</h3><div class="keys">${macActions.map(([id,label,key])=>`<button data-mac-action="${id}">${T(label)}<small>${key}</small></button>`).join('')}</div><p class="note">${T('viewer.mac.note')}</p>`;
}
