// The sound player's suspend() / resume() calls, against both orders browsers use (no browser,
// no speakers): Chromium marks the context suspended when suspend() is called and leaves a
// resume() that a later suspend() overtakes pending; WebKit changes the state only when each
// call lands. Both carry out the calls in order. Whatever the timing, the last call wins; a
// browser that refuses sound until a click is asked once per resume(), never again on its own.
//   node scripts/audio-player-test.mjs      (ITDA_PLAYER=<audio.js> checks another copy)
import fs from 'node:fs';
import assert from 'node:assert/strict';
const file=process.env.ITDA_PLAYER||new URL('../web/viewer/novnc-src/audio.js',import.meta.url);
const {Player}=await import('data:text/javascript;base64,'+fs.readFileSync(file).toString('base64'));
const turn=()=>new Promise(r=>setTimeout(r,0));

function engine(kind,{allowed=true,state='running'}={}){
    return class{
        constructor(){this.state=state;this.calls=[];this.queue=[];}
        call(to){
            this.calls.push(to);
            if(kind==='chromium'&&to==='suspended'&&this.state!=='closed')this.state='suspended';
            return new Promise((resolve,reject)=>this.queue.push({to,resolve,reject}));
        }
        suspend(){return this.call('suspended');}
        resume(){return this.call('running');}
        close(){this.state='closed';return Promise.resolve();}
        // The audio thread: each queued call lands in its own later turn, in order.
        async land(){
            while(this.queue.length){
                await turn();
                const c=this.queue.shift();
                if(c.to==='running'&&!allowed){c.reject(Object.assign(Error('needs a click'),{name:'NotAllowedError'}));continue;}
                if(kind==='chromium'&&c.to==='running'&&this.queue.some(n=>n.to==='suspended'))continue; // (left pending)
                this.state=c.to;c.resolve();
            }
            await turn();
        }
    };
}

// stop() and resume() in one turn, in every order up to five calls, from a running context.
for(const kind of ['chromium','webkit'])for(const seq of ['S','SR','SRS','SRSR','SRSRS','SS','SRR','RS']){
    const p=new Player(engine(kind));
    for(const op of seq)op==='S'?p.stop():p.resume();
    await p.ctx.land();
    const want=seq.at(-1)==='S'?'suspended':'running';
    assert.equal(p.ctx.state,want,`${kind} ${seq}: the last call wins`);
    // The next call still takes effect.
    want==='running'?p.stop():p.resume();
    await p.ctx.land();
    assert.equal(p.ctx.state,want==='running'?'suspended':'running',`${kind} ${seq}: then the next one`);
}
console.log('PASS: the last of stop() / resume() wins in Chromium and WebKit order');

// The same with a turn between the calls (a reconnect a moment after the drop).
for(const kind of ['chromium','webkit']){
    const p=new Player(engine(kind));
    p.stop();await p.ctx.land();assert.equal(p.ctx.state,'suspended');
    p.resume();await p.ctx.land();assert.equal(p.ctx.state,'running',`${kind}: resumed after a settled stop`);
    const before=p.ctx.calls.length;p.resume();p.resume();await p.ctx.land();
    assert.equal(p.ctx.calls.length,before,`${kind}: no call while already running and settled`);
}
console.log('PASS: settled calls and no extra calls once settled');

// Sound the browser won't start yet (no click): one resume() per request, made at once (from
// the click itself, so the browser counts it), and not repeated in the background.
for(const kind of ['chromium','webkit']){
    const Ctx=engine(kind,{allowed:false,state:'suspended'});
    const p=new Player(Ctx);
    p.resume();
    assert.deepEqual(p.ctx.calls,['running'],`${kind}: resume() calls the context before returning`);
    for(let i=0;i<5;i++)await p.ctx.land();
    assert.deepEqual(p.ctx.calls,['running'],`${kind}: a refused start is not retried`);
    assert.equal(p.running,false);
    p.stop();p.resume();await p.ctx.land();
    for(let i=0;i<5;i++)await p.ctx.land();
    assert.equal(p.ctx.calls.filter(c=>c==='running').length,2,`${kind}: one more try per resume()`);
}
console.log('PASS: a start the browser refuses is tried once per resume()');

// A closed context is left alone.
{
    const p=new Player(engine('webkit'));
    p.close();p.stop();p.resume();
    assert.deepEqual(p.ctx.calls,[],'no calls on a closed context');
}
console.log('PASS: a closed context gets no calls');
