import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';

const [tools, packageDir, engine = 'chromium'] = process.argv.slice(2);
assert(tools && packageDir && ['chromium', 'firefox', 'webkit'].includes(engine));
const require = createRequire(resolve(tools, 'package.json'));
const playwright = require('playwright');
// Use the already locked browser harness's server implementation; no new
// product dependency, relay implementation or protocol client is introduced.
const {wsServer: WebSocketServer} = require(resolve(tools, 'node_modules/playwright-core/lib/utilsBundle.js'));
const wss = new WebSocketServer({noServer: true});
const sockets = new Set();
const upgrades = [];
const observed = [];
process.on('uncaughtExceptionMonitor',()=>console.error(JSON.stringify({engine,upgrades,observed})));
const vectors = JSON.parse(await readFile('contracts/conformance/vectors/event/verified_admission.v1.json','utf8'));
const event = vectors.vectors[1].input.event;

const observer = `
const ActualWebSocket=globalThis.WebSocket, observedSockets=[];
const actualTimeout=globalThis.setTimeout,actualClear=globalThis.clearTimeout,activeTimers=new Set();
globalThis.setTimeout=(callback,delay,...args)=>{
  let id;id=actualTimeout.call(globalThis,(...values)=>{activeTimers.delete(id);callback(...values);},delay,...args);activeTimers.add(id);return id;
};
globalThis.clearTimeout=id=>{activeTimers.delete(id);return actualClear.call(globalThis,id);};
globalThis.WebSocket=class extends ActualWebSocket {
  constructor(...args){super(...args);observedSockets.push(this);}
};
globalThis.waitForBrowserSocketClose=async route=>{
  const socket=observedSockets.findLast(socket=>socket.url.endsWith('/'+route));
  if(!socket)throw Error('missing actual socket: '+route);
  const deadline=performance.now()+5000;
  while(socket.readyState!==ActualWebSocket.CLOSED){
    if(performance.now()>=deadline)throw Error('socket did not close: '+route);
    await new Promise(resolve=>setTimeout(resolve,10));
  }
};
globalThis.forceBrowserSocketBackpressure=()=>{
  Object.defineProperty(observedSockets.at(-1),'bufferedAmount',{get(){return 4*1024*1024;}});
};
async function verifyCleanup(checkTimers=true,expectedStalls=2){
  await new Promise(resolve=>setTimeout(resolve,80));
  for(const socket of observedSockets){
    if(socket.onopen||socket.onmessage||socket.onerror||socket.onclose)throw Error('retained socket callback');
    if(socket.readyState!==ActualWebSocket.CLOSED)throw Error('retained open socket: '+socket.url+' state='+socket.readyState);
  }
  const inert=['unpolled','cancelled-owner','revoked-owner','expired-owner','closed-owner'];
  if(observedSockets.some(socket=>inert.some(route=>socket.url.endsWith('/'+route))))throw Error('inert or expired connection performed I/O');
  if(observedSockets.filter(socket=>socket.url.endsWith('/stall')).length!==expectedStalls)throw Error('missing original pending handshake attempts');
  if(checkTimers && activeTimers.size)throw Error('retained browser socket timer: '+activeTimers.size);
  return observedSockets.length;
}`;
const isolateByteBudget=engine==='chromium';
const initialize = `
const {default:init,verify_socket,verify_scope,verify_shared_session,verify_byte_budget,fixture_event}=await import('./fixture.js');await init();`;
const socketCases = `
const passed=Array.from(await verify_socket(base,${!isolateByteBudget}));const directDisposed=await verifyCleanup();
const scope=Array.from(await verify_scope(base));const scopeDisposed=await verifyCleanup(true,3);`;
const byteBudgetCase = `
await verify_byte_budget(base);
const byteBudgetDisposed=await verifyCleanup(true,0);
if(byteBudgetDisposed!==1)throw Error('missing byte-budget socket disposal');
return {byteBudget:'bytes',byteBudgetDisposed};`;
const sharedCases = expectedStalls => `
const shared=Array.from(await verify_shared_session(base));
const disposed=await verifyCleanup(false,${expectedStalls});const expectedRaw=fixture_event();`;
// Give Chromium and WebKit fresh network tasks for shared relay cases after
// the socket cases deliberately abandon HTTP upgrades.
const cohorts = new Map(engine!=='firefox' ? [
  ['socket',`${initialize}${socketCases}return {passed,scope,directDisposed,scopeDisposed};`],
  ['shared',`${initialize}${sharedCases(0)}return {shared,disposed,expectedRaw};`],
  // Give Chromium's aggregate byte-budget case its own browser process.
  ...(isolateByteBudget ? [['bytes',`${initialize}${byteBudgetCase}`]] : []),
] : [
  ['combined',`${initialize}${socketCases}${sharedCases(3)}return {passed,scope,shared,directDisposed,scopeDisposed,disposed,expectedRaw};`],
]);
const workerScript = execute => `${observer}
self.onmessage=async event=>{try{const base=event.data;const run=async()=>{${execute}};self.postMessage(await run());}
catch(error){self.postMessage({error:String(error)});}};`;
const server = createServer(async (req, res) => {
  try {
    if(req.url==='/'){res.setHeader('content-type','text/html');res.end('<!doctype html><title>Browser socket fixture</title>');return;}
    for(const [cohort,execute] of cohorts){
      if(req.url===`/worker.js?cohort=${cohort}`){res.setHeader('content-type','text/javascript');res.end(workerScript(execute));return;}
    }
    const name = new Map([['/fixture.js','fixture.js'],['/fixture_bg.wasm','fixture_bg.wasm']]).get(req.url);
    if(!name){res.statusCode=404;res.end();return;}
    res.setHeader('content-type',name.endsWith('.wasm')?'application/wasm':'text/javascript');
    res.end(await readFile(resolve(packageDir,name)));
  } catch {res.statusCode=500;res.end();}
});
server.on('connection',socket=>{sockets.add(socket);socket.on('close',()=>sockets.delete(socket));});
server.on('upgrade',(req,socket,head)=>{
  upgrades.push(req.url);
  if(req.url==='/stall')return; // Original pending HTTP upgrade, closed by its owner.
  wss.handleUpgrade(req,socket,head,ws=>{
    ws.on('error',()=>{});
    if(req.url==='/echo')ws.on('message',(data,binary)=>{observed.push({route:req.url,binary,bytes:data.length});ws.send(data,{binary});});
    else if(req.url==='/oversize')ws.send('a'.repeat(1025));
    else if(req.url==='/unicode')ws.send('é'.repeat(800));
    else if(req.url==='/binary-large')ws.send(Buffer.alloc(1025));
    else if(req.url==='/items')for(let i=0;i<257;i++)ws.send('');
    else if(req.url==='/bytes')for(let i=0;i<9;i++)ws.send(Buffer.alloc(512*1024));
    else if(req.url==='/disconnect'){ws.send('before close');ws.close(1000,'peer done');}
    else if(req.url.startsWith('/shared-'))ws.on('message',(data,binary)=>{
      if(binary)return;
      const wire=data.toString(),message=JSON.parse(wire);
      observed.push({route:req.url,wire});
      if(message[0]==='REQ'){
        if(req.url==='/shared-disconnect'){ws.close(1000,'history interrupted');return;}
        if(req.url==='/shared-observer')return;
        ws.send(JSON.stringify(['EVENT',message[1],event]));
        ws.send(JSON.stringify(['EOSE',message[1]]));
      }else if(message[0]==='EVENT'){
        if(req.url==='/shared-noack')return;
        if(req.url==='/shared-badack'){ws.send(JSON.stringify(['OK',message[1].id+'00',true,'']));return;}
        ws.send(JSON.stringify(['OK','11'.repeat(32),true,'unrelated']));
        ws.send(JSON.stringify(['OK',message[1].id,req.url!=='/shared-negative','']));
      }
    });
  });
});
await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
const base=`ws://127.0.0.1:${server.address().port}`;
let browser;
const deadline=setTimeout(()=>{void browser?.close();},120000);deadline.unref();
try {
  // The locked Juggler driver asserts when worker WebSocket-open events lack
  // its page request record. Use its supported BiDi channel with the exact same
  // cached Firefox executable; retain every real worker/product assertion.
  const automation=engine==='firefox'?'webdriver_bidi':'playwright';
  const options={headless:true};
  if(engine==='firefox')Object.assign(options,{channel:'moz-firefox-nightly',executablePath:playwright.firefox.executablePath()});
  if(engine==='chromium')options.channel='chromium';
  const errors=[],expectedUserAgentDiagnostics=[];
  const expectedDiagnostics=new Set([
    `Firefox can’t establish a connection to the server at ${base}/stall.`,
    `The connection to ${base}/stall was interrupted while the page was loading.`,
  ]);
  const onPageError=error=>{
    // BiDi reports these user-agent diagnostics as script errors for the two
    // deliberately interrupted handshakes. Retain the exact messages separately;
    // every other error still fails, including exceptions from product code.
    if(engine==='firefox' && automation==='webdriver_bidi' && expectedDiagnostics.has(error.message))expectedUserAgentDiagnostics.push(error.message);
    else errors.push(error.message);
  };
  const runCohort=async (cohort,execute)=>{
    browser=await playwright[engine].launch(options);
    const version=browser.version();
    const newPage=async ()=>{
      const page=await browser.newPage();
      page.on('pageerror',onPageError);
      await page.goto(`http://127.0.0.1:${server.address().port}/`);
      return page;
    };
    const page=await newPage();
    await page.addScriptTag({content:observer});
    const main=await page.evaluate(new Function('base',`return (async()=>{${execute}})();`),base);
    console.error(JSON.stringify({phase:'main_completed',cohort,engine,result:main}));
    // Prove DOM disposal in each original context before releasing its page.
    await page.close();
    const workerPage=await newPage();
    const dedicated=await workerPage.evaluate(({base,cohort})=>new Promise((resolve,reject)=>{
      const worker=new Worker(`./worker.js?cohort=${cohort}`,{type:'module'});
      worker.onerror=event=>{worker.terminate();reject(Error(event.message));};
      worker.onmessage=event=>{worker.terminate();event.data.error?reject(Error(event.data.error)):resolve(event.data);};
      worker.postMessage(base);
    }),{base,cohort});
    await browser.close();
    browser=undefined;
    return {main,dedicated,version};
  };
  const main={},dedicated={};
  let version;
  for(const [cohort,execute] of cohorts){
    const run=await runCohort(cohort,execute);
    version??=run.version;
    assert.equal(run.version,version);
    Object.assign(main,run.main);
    Object.assign(dedicated,run.dedicated);
  }
  if(isolateByteBudget){
    for(const result of [main,dedicated]){
      const boundary=result.passed.indexOf('original budget refusal');
      assert(boundary>=0);
      result.passed.splice(boundary,0,result.byteBudget);
    }
  }
  assert.equal(main.passed.length,19);
  assert.equal(main.shared.length,7);
  assert.equal(main.scope.length,4);
  assert.deepEqual(main,dedicated);
  assert.deepEqual(errors,[]);
  assert(!upgrades.includes('/unpolled'));
  const publications=observed.filter(item=>item.wire?.startsWith('["EVENT",'));
  const publicationRoutes=['/shared-accept','/shared-negative','/shared-noack','/shared-badack'];
  assert.deepEqual(publications.map(item=>item.route),[...publicationRoutes,...publicationRoutes]);
  for(const publication of publications)assert.equal(publication.wire,`["EVENT",${main.expectedRaw}]`);
  // A deadline may expire before the user agent transmits an HTTP upgrade.
  assert(upgrades.filter(path=>path==='/stall').length<=6);
  assert(expectedUserAgentDiagnostics.length<=12);
  console.log(JSON.stringify({engine,automation,version,main,dedicated,pageErrors:errors,expectedUserAgentDiagnostics,upgrades,observed}));
} finally {
  clearTimeout(deadline);
  await browser?.close();
  for(const client of wss.clients)client.terminate();
  for(const socket of sockets)socket.destroy();
  await new Promise(resolve=>wss.close(resolve));
  await new Promise(resolve=>server.close(resolve));
}
