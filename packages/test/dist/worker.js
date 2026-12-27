import{$ as o_,A as S$,B as r0,C as F1,D as x$,E as E1,F as d0,G as Y1,H as X1,I as x1,J as k1,K as k$,L as y1,M as b1,N as h1,O as g1,P as f1,Q as v1,R as m1,S as F_,T as U_,U as y$,V as b$,W as R$,X as H_,Y as O$,Z as z0,_ as z1,a as H1,aa as a_,b as e$,c as r1,d as _2,e as S_,ea as Y2,f as W1,fa as J2,g as x_,ga as k_,h as s1,ha as X2,i as $2,j as D0,k as P0,ka as h_,l as u,la as g_,m as Z2,n as H$,o as D$,p as Q2,q as J1,r as G2,s as o1,t as R1,u as l1,v as n0,x as I1,y as k0,z as R0}from"./index-abfh9tbd.js";import{createHash as D6,randomUUID as y_}from"node:crypto";import w0 from"node:fs";import Q0 from"node:fs/promises";import q from"node:path";import R6 from"node:readline";import{pathToFileURL as t1}from"node:url";import{createHash as r_,randomUUID as A2}from"node:crypto";import l_ from"node:fs";import p0 from"node:fs/promises";import q1 from"node:path";var B2=new Set(["_","t","ts","timestamp","nonce","state","cb","cachebust","cache_bust","requestid","request_id","correlationid","correlation_id","traceid","trace_id","x-request-id"]),M2=new Set(["timestamp","createdat","updatedat","created_at","updated_at","nonce","requestid","request_id","correlationid","correlation_id","idempotencykey","idempotency_key","clienttimestamp","client_timestamp"]),H2=/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi,D2=/\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})\b/g,R2=/\b1[5-9]\d{11}\b/g,p_=new Set(["content-encoding","content-length","transfer-encoding","connection"]);function t_(_,$,Z){let Q=typeof _==="string"?{mode:_}:_&&typeof _==="object"?{..._}:{},G=($?.trim()||Q.mode||"").toLowerCase();if(!G||G==="off")return;if(G!=="record"&&G!=="replay"&&G!=="auto")throw Error(`Invalid mock mode "${G}". Expected one of: record, replay, auto, off`);let Y=(Z?.trim()||Q.dir?.trim()||".playright/mocks").trim();return{mode:G,dir:Y,url:Q.url,filter:Q.filter==="all"?"all":"api",strict:Q.strict??!0,ignoreQueryParams:Array.isArray(Q.ignoreQueryParams)?Q.ignoreQueryParams:[],ignoreBodyFields:Array.isArray(Q.ignoreBodyFields)?Q.ignoreBodyFields:[]}}function L1(_){return _.replace(H2,"<uuid>").replace(D2,"<timestamp>").replace(R2,"<epoch>")}function O2(_,$=[]){let Z=new Set(B2);for(let N of $)Z.add(N.toLowerCase());let Q=z1(_),G;try{G=new URL(Q)}catch{return Y_(L1(Q))}let Y=G.hostname==="localhost"||G.hostname==="127.0.0.1"||G.hostname==="[::1]"?"localhost":G.host.toLowerCase(),J=Y_(L1(G.pathname)),X=[];for(let[N,V]of G.searchParams.entries()){if(Z.has(N.toLowerCase()))continue;X.push([N,Y_(L1(V))])}X.sort((N,V)=>N[0]===V[0]?N[1].localeCompare(V[1]):N[0].localeCompare(V[0]));let K=X.length>0?`?${X.map(([N,V])=>`${encodeURIComponent(N)}=${encodeURIComponent(V)}`).join("&")}`:"";return`${Y}${J}${K}`}function J_(_,$){if(_===null||_===void 0)return _;if(typeof _==="string")return L1(_);if(typeof _!=="object")return _;if(Array.isArray(_))return _.map((G)=>J_(G,$));let Z=_,Q={};for(let G of Object.keys(Z).sort())if($.has(G.toLowerCase()))Q[G]="<volatile>";else Q[G]=J_(Z[G],$);return Q}function I2(_,$=[]){if(!_)return;let Z=new Set(M2);for(let Y of $)Z.add(Y.toLowerCase());let Q;try{let Y=JSON.parse(_);Q=JSON.stringify(J_(Y,Z))}catch{Q=L1(_)}return{hash:r_("sha256").update(Q).digest("hex").slice(0,16),canonicalText:Q}}function q2(_,$,Z,Q){let G=_.toUpperCase(),Y=O2($,Q?.ignoreQueryParams),J=I2(Z,Q?.ignoreBodyFields);return{key:J?`${G} ${Y}#${J.hash}`:`${G} ${Y}`,canonicalUrl:Y,bodyHash:J?.hash}}function i_(_){return o_(_,"<redacted>")}function Y_(_){return z0(_,"<redacted>")}function s_(_,$){return a_(_,$,"<redacted>")}function F2(_){let $=r_("sha256").update(_).digest("hex").slice(0,8);return`${_.toLowerCase().replace(/[^a-z0-9]+/g,"-").replace(/^-+|-+$/g,"").slice(0,64)||"test"}-${$}.mock.json`}class U1{vaultPath;effectiveMode;testId;config;recordedEntries=[];replayIndex=new Map;replayCursor=new Map;flushed=!1;misses=[];constructor(_,$,Z,Q,G){if(this.vaultPath=_,this.effectiveMode=$,this.testId=Z,this.config=Q,G)for(let Y of G.entries){let J=this.replayIndex.get(Y.key)??[];J.push(Y),this.replayIndex.set(Y.key,J)}}static async attach(_,$,Z,Q){let G=q1.isAbsolute(Q.dir)?Q.dir:q1.resolve(Z,Q.dir),Y=q1.join(G,F2($)),J,X,K=async()=>{let W=await p0.lstat(Y);if(W.isSymbolicLink()||!W.isFile())throw Error(`Refusing to load non-regular or symlinked mock vault at ${Y}`);let L=await p0.readFile(Y,"utf8");try{return JSON.parse(L)}catch(T){throw Error(`Failed to parse PlayRight Mock Vault at ${Y}: ${T instanceof Error?T.message:String(T)}`)}};if(Q.mode==="record")J="record";else if(Q.mode==="replay"){if(J="replay",l_.existsSync(Y))X=await K();else if(Q.strict)throw Error(`PlayRight Mock Vault not found for "${$}" at ${Y}. Record it first with --mock=record or --mock=auto.`)}else if(l_.existsSync(Y))J="replay",X=await K();else J="record";let N=new U1(Y,J,$,Q,X),V=Q.url??"**/*";return await _.route(V,(W,L)=>N.handleRoute(W,L)),N}shouldIntercept(_){if(this.config.filter==="all")return!0;let $=_.resourceType();return $==="fetch"||$==="xhr"}async handleRoute(_,$){if(!this.shouldIntercept($)){await _.continue();return}let Z=$.method(),Q=$.url(),G=$.postData(),{key:Y,canonicalUrl:J,bodyHash:X}=q2(Z,Q,G,{ignoreQueryParams:this.config.ignoreQueryParams,ignoreBodyFields:this.config.ignoreBodyFields});if(this.effectiveMode==="replay"){let H=this.replayIndex.get(Y);if(H&&H.length>0){let R=this.replayCursor.get(Y)??0,C=H[Math.min(R,H.length-1)];this.replayCursor.set(Y,R+1);let f=C.response.bodyEncoding==="base64"?Buffer.from(C.response.body,"base64"):Buffer.from(C.response.body,"utf8"),c={};for(let[l,A0]of Object.entries(C.response.headers)){if(A0==="<redacted>")continue;if(!p_.has(l.toLowerCase()))c[l]=A0}await _.fulfill({status:C.response.status,headers:c,body:f});return}if(this.misses.push(Y),this.config.strict)await _.fulfill({status:502,contentType:"application/json",body:JSON.stringify({error:"PlayRight Mock Vault miss",key:Y,vault:this.vaultPath})});else await _.continue();return}let K,N,V;try{let H=await _.fetch();K=H.status(),N=H.headers(),V=await H.body()}catch{await _.abort().catch(()=>{});return}let W=N["content-type"]||N["Content-Type"]||"",L,T;if(F1(W))L=s_(V.toString("utf8"),W),T="utf8";else L=V.toString("base64"),T="base64";let B=await $.allHeaders().catch(()=>$.headers()),z=G?s_(G,B["content-type"]).slice(0,2048):void 0;this.recordedEntries.push({key:Y,request:{method:Z.toUpperCase(),url:z1(Q),canonicalUrl:J,headers:i_(B),...X?{bodyHash:X}:{},...z?{bodyPreview:z}:{}},response:{status:K,headers:i_(N),body:L,bodyEncoding:T}});let M={};for(let[H,R]of Object.entries(N))if(!p_.has(H.toLowerCase()))M[H]=R;await _.fulfill({status:K,headers:M,body:V})}async flush(){if(this.flushed||this.effectiveMode!=="record")return;this.flushed=!0;let _=q1.dirname(this.vaultPath);await p0.mkdir(_,{recursive:!0});let $={version:1,testId:this.testId,recordedAt:new Date().toISOString(),entries:this.recordedEntries},Z=JSON.stringify($,null,2),Q=`${this.vaultPath}.tmp.${process.pid}.${A2()}`;try{await p0.writeFile(Q,Z,{encoding:"utf8",mode:384,flag:"wx"}),await p0.chmod(Q,384).catch(()=>{}),await p0.rename(Q,this.vaultPath)}catch(G){throw await p0.unlink(Q).catch(()=>{}),G}}}var U2=500;class X_{id;loopClient;drainClient;emitter=new Y1;delivered=0;detached=!1;constructor(_,$){this.id=$,this.loopClient=new u(_),this.drainClient=new u(_)}afterSend(){}onStop(){}async send(_,$){if(this.detached)throw Error(`CDPSession.send(${_}): the CDP session is detached`);let Z=await this.sendCommand(_,$??{});return await this.afterSend(),Z.data?.payload??{}}on(_,$){return this.emitter.addEventListener(_,$,!1),this}addListener(_,$){return this.emitter.addEventListener(_,$,!1),this}once(_,$){return this.emitter.addEventListener(_,$,!0),this}off(_,$){return this.emitter.removeEventListener(_,$),this}removeListener(_,$){return this.emitter.removeEventListener(_,$),this}removeAllListeners(_){return this.emitter.removeAllEventListeners(_),this}async detach(){if(this.detached)return;this.stop(),await this.detachCommand()}startLoop(){this.runLoop()}async runLoop(){while(!this.detached)try{await this.read(this.loopClient,U2)}catch{break}this.stop()}async read(_,$){if(this.detached)return;let Q=(await this.pollCommand(_,$)).data?.payload;for(let G of Q?.events??[]){if(this.detached)return;if(G.seq<=this.delivered)continue;this.delivered=G.seq,this.emitter.emitEvent(G.method,[G.params])}if(Q?.detached)this.stop()}stop(){if(this.detached)return;this.detached=!0,this.onStop(),this.loopClient.close(),this.drainClient.close()}}class j1 extends X_{host;hookKey;static async attach(_){let Z=(await _.client.send(_.sessionId,"cdp_session_attach")).data?.payload?.cdp_session_id;if(!Z)throw Error("newCDPSession: playrightd returned no CDP session id");return new j1(_,Z)}constructor(_,$){super(_.socketPath,$);this.host=_,this.hookKey=`cdp:${$}`,_.client.setSessionHook(_.sessionId,{before:async()=>{},after:()=>this.read(this.drainClient,0)},this.hookKey),this.startLoop()}sendCommand(_,$){return this.host.client.send(this.host.sessionId,"cdp_session_send",{cdp_session_id:this.id,method:_,params:$})}pollCommand(_,$){return _.send(this.host.sessionId,"cdp_session_poll",{cdp_session_id:this.id,after_seq:this.delivered,timeout_ms:$})}async detachCommand(){await this.host.client.send(this.host.sessionId,"cdp_session_detach",{cdp_session_id:this.id})}onStop(){this.host.client.setSessionHook(this.host.sessionId,null,this.hookKey)}}class C1 extends X_{host;static async attach(_){let Z=(await _.client.send("default","browser_cdp_session_attach",{engine:_.engine})).data?.payload?.cdp_session_id;if(!Z)throw Error("newBrowserCDPSession: playrightd returned no CDP session id");return new C1(_,Z)}constructor(_,$){super(_.socketPath,$);this.host=_,this.startLoop()}sendCommand(_,$){return this.host.client.send("default","browser_cdp_session_send",{engine:this.host.engine,cdp_session_id:this.id,method:_,params:$})}async afterSend(){await this.read(this.drainClient,0).catch(()=>{return})}pollCommand(_,$){return _.send("default","browser_cdp_session_poll",{engine:this.host.engine,cdp_session_id:this.id,after_seq:this.delivered,timeout_ms:$})}async detachCommand(){await this.host.client.send("default","browser_cdp_session_detach",{engine:this.host.engine,cdp_session_id:this.id},{privileged:!0})}}async function e_(_,$,Z){let Q=(async()=>{try{let X=(await _.send("default","lease_test_context",{engine:$},{privileged:!0})).data?.payload?.session_id;if(!X)return"failed";return await _.send(X,"release_test_context",{},{privileged:!0}),"ready"}catch{return"failed"}})(),G,Y=new Promise((J)=>{G=setTimeout(()=>J("stalled"),Z)});try{return await Promise.race([Q,Y])}finally{if(G)clearTimeout(G)}}import n1 from"node:fs";import Z0 from"node:fs/promises";import T0 from"node:path";var _$=`var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __hasOwnProp = Object.prototype.hasOwnProperty;
function __accessProp(key) {
  return this[key];
}
var __toCommonJS = (from) => {
  var entry = (__moduleCache ??= new WeakMap).get(from), desc;
  if (entry)
    return entry;
  entry = __defProp({}, "__esModule", { value: true });
  if (from && typeof from === "object" || typeof from === "function") {
    for (var key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(entry, key))
        __defProp(entry, key, {
          get: __accessProp.bind(from, key),
          enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable
        });
  }
  __moduleCache.set(from, entry);
  return entry;
};
var __moduleCache;
var __returnValue = (v) => v;
function __exportSetter(name, newValue) {
  this[name] = __returnValue.bind(null, newValue);
}
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, {
      get: all[name],
      enumerable: true,
      configurable: true,
      set: __exportSetter.bind(all, name)
    });
};

// playwright/packages/injected/src/clock.ts
var exports_clock = {};
__export(exports_clock, {
  install: () => install,
  inject: () => inject,
  createClock: () => createClock,
  ClockController: () => ClockController
});
module.exports = __toCommonJS(exports_clock);
class ClockController {
  _now;
  _duringTick = false;
  _timers;
  _uniqueTimerId = idCounterStart;
  _embedder;
  disposables = [];
  _log = [];
  _realTime;
  _currentRealTimeTimer;
  constructor(embedder) {
    this._timers = new Map;
    this._now = { time: asWallTime(0), isFixedTime: false, ticks: 0, origin: asWallTime(-1) };
    this._embedder = embedder;
  }
  uninstall() {
    this.disposables.forEach((dispose) => dispose());
    this.disposables.length = 0;
  }
  now() {
    this._replayLogOnce();
    this._syncRealTime();
    return this._now.time;
  }
  install(time) {
    this._replayLogOnce();
    this._innerInstall(asWallTime(time));
  }
  setSystemTime(time) {
    this._replayLogOnce();
    this._innerSetTime(asWallTime(time));
  }
  setFixedTime(time) {
    this._replayLogOnce();
    this._innerSetFixedTime(asWallTime(time));
  }
  performanceNow() {
    this._replayLogOnce();
    this._syncRealTime();
    return this._now.ticks;
  }
  _syncRealTime() {
    if (!this._realTime)
      return;
    const now = this._embedder.performanceNow();
    const sinceLastSync = now - this._realTime.lastSyncTicks;
    if (sinceLastSync > 0) {
      this._advanceNow(shiftTicks(this._now.ticks, sinceLastSync));
      this._realTime.lastSyncTicks = now;
    }
  }
  _innerSetTime(time) {
    this._now.time = time;
    this._now.isFixedTime = false;
    if (this._now.origin < 0)
      this._now.origin = this._now.time;
  }
  _innerInstall(time) {
    if (this._now.origin < 0)
      this._now.ticks = 0;
    this._innerSetTime(time);
  }
  _innerSetFixedTime(time) {
    this._innerSetTime(time);
    this._now.isFixedTime = true;
  }
  _advanceNow(to) {
    if (this._now.ticks > to) {
      return;
    }
    if (!this._now.isFixedTime)
      this._now.time = asWallTime(this._now.time + to - this._now.ticks);
    this._now.ticks = to;
  }
  async log(type, time, param) {
    this._log.push({ type, time, param });
  }
  async runFor(ticks) {
    this._replayLogOnce();
    if (ticks < 0)
      throw new TypeError("Negative ticks are not supported");
    await this._runWithDisabledRealTimeSync(async () => {
      await this._runTo(shiftTicks(this._now.ticks, ticks));
    });
  }
  async _runTo(to) {
    to = Math.ceil(to);
    if (this._now.ticks > to)
      return;
    let firstException;
    while (true) {
      const result = await this._callFirstTimer(to);
      if (!result.timerFound)
        break;
      firstException = firstException || result.error;
    }
    this._advanceNow(to);
    if (firstException)
      throw firstException;
  }
  async pauseAt(time) {
    this._replayLogOnce();
    await this._innerPause();
    const toConsume = time - this._now.time;
    await this._innerFastForwardTo(shiftTicks(this._now.ticks, toConsume));
    return toConsume;
  }
  async _innerPause() {
    this._realTime = undefined;
    await this._currentRealTimeTimer?.dispose();
    this._currentRealTimeTimer = undefined;
  }
  resume() {
    this._replayLogOnce();
    this._innerResume();
  }
  _innerResume() {
    const now = this._embedder.performanceNow();
    this._realTime = { startTicks: now, lastSyncTicks: now };
    this._updateRealTimeTimer();
  }
  _updateRealTimeTimer() {
    if (this._currentRealTimeTimer?.promise) {
      return;
    }
    const firstTimer = this._firstTimer();
    const nextTick = Math.min(firstTimer ? firstTimer.callAt : this._now.ticks + maxTimeout, this._now.ticks + 100);
    const callAt = this._currentRealTimeTimer ? Math.min(this._currentRealTimeTimer.callAt, nextTick) : nextTick;
    if (this._currentRealTimeTimer) {
      this._currentRealTimeTimer.cancel();
      this._currentRealTimeTimer = undefined;
    }
    const realTimeTimer = {
      callAt,
      promise: undefined,
      cancel: this._embedder.setTimeout(() => {
        this._replayLogOnce();
        if (this._currentRealTimeTimer !== realTimeTimer)
          return;
        this._syncRealTime();
        realTimeTimer.promise = this._runTo(this._now.ticks).catch((e) => console.error(e));
        realTimeTimer.promise.then(() => {
          if (this._currentRealTimeTimer !== realTimeTimer)
            return;
          this._currentRealTimeTimer = undefined;
          if (this._realTime)
            this._updateRealTimeTimer();
        });
      }, callAt - this._now.ticks),
      dispose: async () => {
        realTimeTimer.cancel();
        await realTimeTimer.promise;
      }
    };
    this._currentRealTimeTimer = realTimeTimer;
  }
  async _runWithDisabledRealTimeSync(fn) {
    if (!this._realTime) {
      await fn();
      return;
    }
    await this._innerPause();
    try {
      await fn();
    } finally {
      this._innerResume();
    }
  }
  async fastForward(ticks) {
    this._replayLogOnce();
    await this._runWithDisabledRealTimeSync(async () => {
      await this._innerFastForwardTo(shiftTicks(this._now.ticks, Math.trunc(ticks)));
    });
  }
  async _innerFastForwardTo(to) {
    if (to < this._now.ticks)
      throw new Error("Cannot fast-forward to the past");
    for (const timer of this._timers.values()) {
      if (to > timer.callAt)
        timer.callAt = to;
    }
    await this._runTo(to);
  }
  addTimer(options) {
    this._replayLogOnce();
    if (options.type === "AnimationFrame" /* AnimationFrame */ && !options.func)
      throw new Error("Callback must be provided to requestAnimationFrame calls");
    if (options.type === "IdleCallback" /* IdleCallback */ && !options.func)
      throw new Error("Callback must be provided to requestIdleCallback calls");
    if (["Timeout" /* Timeout */, "Interval" /* Interval */].includes(options.type) && !options.func && options.delay === undefined)
      throw new Error("Callback must be provided to timer calls");
    let delay = options.delay ? +options.delay : 0;
    if (!Number.isFinite(delay))
      delay = 0;
    delay = delay > maxTimeout ? 1 : delay;
    delay = Math.max(0, delay);
    const timer = {
      type: options.type,
      func: options.func,
      args: options.args || [],
      delay,
      callAt: shiftTicks(this._now.ticks, delay || (this._duringTick ? 1 : 0)),
      createdAt: this._now.ticks,
      id: this._uniqueTimerId++,
      error: new Error
    };
    this._timers.set(timer.id, timer);
    if (this._realTime)
      this._updateRealTimeTimer();
    return timer.id;
  }
  countTimers() {
    return this._timers.size;
  }
  _firstTimer(beforeTick) {
    let firstTimer = null;
    for (const timer of this._timers.values()) {
      const isInRange = beforeTick === undefined || timer.callAt <= beforeTick;
      if (isInRange && (!firstTimer || compareTimers(firstTimer, timer) === 1))
        firstTimer = timer;
    }
    return firstTimer;
  }
  _takeFirstTimer(beforeTick) {
    const timer = this._firstTimer(beforeTick);
    if (!timer)
      return null;
    this._advanceNow(timer.callAt);
    if (timer.type === "Interval" /* Interval */)
      timer.callAt = shiftTicks(timer.callAt, timer.delay);
    else
      this._timers.delete(timer.id);
    return timer;
  }
  async _callFirstTimer(beforeTick) {
    const timer = this._takeFirstTimer(beforeTick);
    if (!timer)
      return { timerFound: false };
    this._duringTick = true;
    try {
      if (typeof timer.func !== "function") {
        let error2;
        try {
          (() => {
            globalThis.eval(timer.func);
          })();
        } catch (e) {
          error2 = e;
        }
        await new Promise((f) => this._embedder.postTask(f));
        return { timerFound: true, error: error2 };
      }
      let args = timer.args;
      if (timer.type === "AnimationFrame" /* AnimationFrame */)
        args = [this._now.ticks];
      else if (timer.type === "IdleCallback" /* IdleCallback */)
        args = [{ didTimeout: false, timeRemaining: () => 0 }];
      let error;
      try {
        timer.func.apply(null, args);
      } catch (e) {
        error = e;
      }
      await new Promise((f) => this._embedder.postTask(f));
      return { timerFound: true, error };
    } finally {
      this._duringTick = false;
    }
  }
  getTimeToNextFrame() {
    this._replayLogOnce();
    return 16 - this._now.ticks % 16;
  }
  clearTimer(timerId, type) {
    this._replayLogOnce();
    if (!timerId) {
      return;
    }
    const id = Number(timerId);
    if (Number.isNaN(id) || id < idCounterStart) {
      const handlerName = getClearHandler(type);
      new Error(\`Clock: \${handlerName} was invoked to clear a native timer instead of one created by the clock library.\`);
    }
    const timer = this._timers.get(id);
    if (timer) {
      if (timer.type === type || timer.type === "Timeout" && type === "Interval" || timer.type === "Interval" && type === "Timeout") {
        this._timers.delete(id);
      } else {
        const clear = getClearHandler(type);
        const schedule = getScheduleHandler(timer.type);
        throw new Error(\`Cannot clear timer: timer created with \${schedule}() but cleared with \${clear}()\`);
      }
    }
  }
  _replayLogOnce() {
    if (!this._log.length)
      return;
    let lastLogTime = -1;
    let isPaused = !this._realTime;
    for (const { type, time, param } of this._log) {
      if (!isPaused && lastLogTime !== -1)
        this._advanceNow(shiftTicks(this._now.ticks, time - lastLogTime));
      lastLogTime = time;
      if (type === "install") {
        this._innerInstall(asWallTime(param));
      } else if (type === "fastForward" || type === "runFor") {
        this._advanceNow(shiftTicks(this._now.ticks, param));
      } else if (type === "pauseAt") {
        isPaused = true;
        this._innerSetTime(asWallTime(param));
      } else if (type === "resume") {
        isPaused = false;
      } else if (type === "setFixedTime") {
        this._innerSetFixedTime(asWallTime(param));
      } else if (type === "setSystemTime") {
        this._innerSetTime(asWallTime(param));
      }
    }
    if (!isPaused) {
      if (lastLogTime > 0)
        this._advanceNow(shiftTicks(this._now.ticks, this._embedder.dateNow() - lastLogTime));
      this._innerResume();
    } else {
      this._realTime = undefined;
      if (!this._currentRealTimeTimer?.promise) {
        this._currentRealTimeTimer?.cancel();
        this._currentRealTimeTimer = undefined;
      }
    }
    this._log.length = 0;
  }
}
function mirrorDateProperties(target, source) {
  for (const prop in source) {
    if (source.hasOwnProperty(prop))
      target[prop] = source[prop];
  }
  target.toString = () => source.toString();
  target.prototype = source.prototype;
  target.parse = source.parse;
  target.UTC = source.UTC;
  target.prototype.toUTCString = source.prototype.toUTCString;
  target.isFake = true;
  return target;
}
function createDate(clock, NativeDate) {
  function ClockDate(year, month, date, hour, minute, second, ms) {
    if (!(this instanceof ClockDate))
      return new NativeDate(clock.now()).toString();
    switch (arguments.length) {
      case 0:
        return new NativeDate(clock.now());
      case 1:
        return new NativeDate(year);
      case 2:
        return new NativeDate(year, month);
      case 3:
        return new NativeDate(year, month, date);
      case 4:
        return new NativeDate(year, month, date, hour);
      case 5:
        return new NativeDate(year, month, date, hour, minute);
      case 6:
        return new NativeDate(year, month, date, hour, minute, second);
      default:
        return new NativeDate(year, month, date, hour, minute, second, ms);
    }
  }
  ClockDate.now = () => clock.now();
  return mirrorDateProperties(ClockDate, NativeDate);
}
function createIntl(clock, NativeIntl) {
  const ClockIntl = {};
  for (const key of Object.getOwnPropertyNames(NativeIntl))
    ClockIntl[key] = NativeIntl[key];
  const nativePrototype = NativeIntl.DateTimeFormat.prototype;
  const nativeFormat = Object.getOwnPropertyDescriptor(nativePrototype, "format").get;
  const nativeFormatToParts = nativePrototype.formatToParts;
  ClockIntl.DateTimeFormat = function(...args) {
    return Reflect.construct(NativeIntl.DateTimeFormat, args, new.target ?? ClockIntl.DateTimeFormat);
  };
  ClockIntl.DateTimeFormat.prototype = Object.create(nativePrototype, {
    ...Object.getOwnPropertyDescriptors(nativePrototype),
    constructor: { value: ClockIntl.DateTimeFormat, writable: true, configurable: true },
    format: {
      get() {
        const format = nativeFormat.call(this);
        return (date) => format(date === undefined ? clock.now() : date);
      },
      configurable: true
    },
    formatToParts: {
      value(date) {
        return nativeFormatToParts.call(this, date === undefined ? clock.now() : date);
      },
      writable: true,
      configurable: true
    }
  });
  ClockIntl.DateTimeFormat.supportedLocalesOf = NativeIntl.DateTimeFormat.supportedLocalesOf;
  return ClockIntl;
}
function createTemporal(clock, NativeTemporal) {
  const NativeNow = NativeTemporal.Now;
  const instant = () => NativeTemporal.Instant.fromEpochMilliseconds(Math.trunc(clock.now()));
  const zonedDateTimeISO = (timeZone) => instant().toZonedDateTimeISO(timeZone ?? NativeNow.timeZoneId());
  const overrides = {
    instant,
    zonedDateTimeISO,
    plainDateTimeISO: (timeZone) => zonedDateTimeISO(timeZone).toPlainDateTime(),
    plainDateISO: (timeZone) => zonedDateTimeISO(timeZone).toPlainDate(),
    plainTimeISO: (timeZone) => zonedDateTimeISO(timeZone).toPlainTime()
  };
  const ClockNow = Object.create(Object.getPrototypeOf(NativeNow), Object.getOwnPropertyDescriptors(NativeNow));
  for (const [key, value] of Object.entries(overrides))
    Object.defineProperty(ClockNow, key, { value, writable: true, enumerable: false, configurable: true });
  const ClockTemporal = Object.create(Object.getPrototypeOf(NativeTemporal), Object.getOwnPropertyDescriptors(NativeTemporal));
  Object.defineProperty(ClockTemporal, "Now", { value: ClockNow, writable: true, enumerable: false, configurable: true });
  return ClockTemporal;
}
function compareTimers(a, b) {
  if (a.callAt < b.callAt)
    return -1;
  if (a.callAt > b.callAt)
    return 1;
  if (a.type === "Immediate" /* Immediate */ && b.type !== "Immediate" /* Immediate */)
    return -1;
  if (a.type !== "Immediate" /* Immediate */ && b.type === "Immediate" /* Immediate */)
    return 1;
  if (a.createdAt < b.createdAt)
    return -1;
  if (a.createdAt > b.createdAt)
    return 1;
  if (a.id < b.id)
    return -1;
  if (a.id > b.id)
    return 1;
}
var maxTimeout = Math.pow(2, 31) - 1;
var idCounterStart = 1000000000000;
function platformOriginals(globalObject) {
  const raw = {
    setTimeout: globalObject.setTimeout,
    clearTimeout: globalObject.clearTimeout,
    setInterval: globalObject.setInterval,
    clearInterval: globalObject.clearInterval,
    requestAnimationFrame: globalObject.requestAnimationFrame ? globalObject.requestAnimationFrame : undefined,
    cancelAnimationFrame: globalObject.cancelAnimationFrame ? globalObject.cancelAnimationFrame : undefined,
    requestIdleCallback: globalObject.requestIdleCallback ? globalObject.requestIdleCallback : undefined,
    cancelIdleCallback: globalObject.cancelIdleCallback ? globalObject.cancelIdleCallback : undefined,
    Date: globalObject.Date,
    performance: globalObject.performance,
    Intl: globalObject.Intl,
    AbortSignal: globalObject.AbortSignal,
    Temporal: globalObject.Temporal
  };
  const bound = { ...raw };
  for (const key of Object.keys(bound)) {
    if (key !== "Date" && key !== "AbortSignal" && typeof bound[key] === "function")
      bound[key] = bound[key].bind(globalObject);
  }
  return { raw, bound };
}
function getScheduleHandler(type) {
  if (type === "IdleCallback" || type === "AnimationFrame")
    return \`request\${type}\`;
  return \`set\${type}\`;
}
function createApi(clock, originals, browserName) {
  return {
    setTimeout: (func, timeout, ...args) => {
      const delay = timeout ? +timeout : timeout;
      return clock.addTimer({
        type: "Timeout" /* Timeout */,
        func,
        args,
        delay
      });
    },
    clearTimeout: (timerId) => {
      if (timerId)
        clock.clearTimer(timerId, "Timeout" /* Timeout */);
    },
    setInterval: (func, timeout, ...args) => {
      const delay = timeout ? +timeout : timeout;
      return clock.addTimer({
        type: "Interval" /* Interval */,
        func,
        args,
        delay
      });
    },
    clearInterval: (timerId) => {
      if (timerId)
        return clock.clearTimer(timerId, "Interval" /* Interval */);
    },
    requestAnimationFrame: (callback) => {
      return clock.addTimer({
        type: "AnimationFrame" /* AnimationFrame */,
        func: callback,
        delay: clock.getTimeToNextFrame()
      });
    },
    cancelAnimationFrame: (timerId) => {
      if (timerId)
        return clock.clearTimer(timerId, "AnimationFrame" /* AnimationFrame */);
    },
    requestIdleCallback: (callback, options) => {
      let timeToNextIdlePeriod = 0;
      if (clock.countTimers() > 0)
        timeToNextIdlePeriod = 50;
      return clock.addTimer({
        type: "IdleCallback" /* IdleCallback */,
        func: callback,
        delay: options?.timeout ? Math.min(options?.timeout, timeToNextIdlePeriod) : timeToNextIdlePeriod
      });
    },
    cancelIdleCallback: (timerId) => {
      if (timerId)
        return clock.clearTimer(timerId, "IdleCallback" /* IdleCallback */);
    },
    Intl: originals.Intl ? createIntl(clock, originals.Intl) : undefined,
    Date: createDate(clock, originals.Date),
    performance: originals.performance ? fakePerformance(clock, originals.performance) : undefined,
    AbortSignal: originals.AbortSignal ? fakeAbortSignal(clock, originals.AbortSignal, browserName) : undefined,
    Temporal: originals.Temporal ? createTemporal(clock, originals.Temporal) : undefined
  };
}
function getClearHandler(type) {
  if (type === "IdleCallback" || type === "AnimationFrame")
    return \`cancel\${type}\`;
  return \`clear\${type}\`;
}

class FakePerformanceEntry {
  name;
  entryType;
  startTime;
  duration;
  constructor(name, entryType, startTime, duration) {
    this.name = name;
    this.entryType = entryType;
    this.startTime = startTime;
    this.duration = duration;
  }
  toJSON() {
    return JSON.stringify({ ...this });
  }
}
function fakePerformance(clock, performance) {
  const result = {
    now: () => clock.performanceNow()
  };
  result.__defineGetter__("timeOrigin", () => clock._now.origin || 0);
  for (const key of Object.keys(performance.__proto__)) {
    if (key === "now" || key === "timeOrigin")
      continue;
    if (key === "getEntries" || key === "getEntriesByName" || key === "getEntriesByType")
      result[key] = () => [];
    else if (key === "mark")
      result[key] = (name) => new FakePerformanceEntry(name, "mark", 0, 0);
    else if (key === "measure")
      result[key] = (name) => new FakePerformanceEntry(name, "measure", 0, 50);
    else
      result[key] = () => {};
  }
  return result;
}
function fakeAbortSignal(clock, abortSignal, browserName) {
  Object.defineProperty(abortSignal, "timeout", {
    value(ms) {
      const controller = new AbortController;
      clock.addTimer({
        delay: ms,
        type: "Timeout" /* Timeout */,
        func: () => controller.abort(new DOMException(browserName === "chromium" ? "signal timed out" : "The operation timed out.", "TimeoutError"))
      });
      return controller.signal;
    }
  });
  return abortSignal;
}
function createClock(globalObject, config = {}) {
  const originals = platformOriginals(globalObject);
  const tasks = [];
  let channel;
  const embedder = {
    dateNow: () => originals.raw.Date.now(),
    performanceNow: () => Math.ceil(originals.raw.performance.now()),
    setTimeout: (task, timeout) => {
      const timerId = originals.bound.setTimeout(task, timeout);
      return () => originals.bound.clearTimeout(timerId);
    },
    setInterval: (task, delay) => {
      const intervalId = originals.bound.setInterval(task, delay);
      return () => originals.bound.clearInterval(intervalId);
    },
    postTask: (task) => {
      if (!channel) {
        channel = new globalObject.MessageChannel;
        channel.port1.onmessage = () => tasks.shift()();
      }
      tasks.push(task);
      channel.port2.postMessage(undefined);
    }
  };
  const clock = new ClockController(embedder);
  const api = createApi(clock, originals.bound, config.browserName);
  return { clock, api, originals: originals.raw };
}
function install(globalObject, config = {}) {
  if (globalObject.Date?.isFake) {
    throw new TypeError(\`Can't install fake timers twice on the same global object.\`);
  }
  const { clock, api, originals } = createClock(globalObject, config);
  const toFake = config.toFake?.length ? config.toFake : Object.keys(originals);
  for (const method of toFake) {
    if (method === "Temporal" && !api.Temporal)
      continue;
    if (method === "Date") {
      globalObject.Date = mirrorDateProperties(api.Date, globalObject.Date);
    } else if (method === "Intl") {
      globalObject.Intl = api[method];
    } else if (method === "AbortSignal") {
      globalObject.AbortSignal = api[method];
    } else if (method === "Temporal") {
      globalObject.Temporal = api[method];
    } else if (method === "performance") {
      globalObject.performance = api[method];
      const kEventTimeStamp = Symbol("playwrightEventTimeStamp");
      Object.defineProperty(Event.prototype, "timeStamp", {
        get() {
          if (!this[kEventTimeStamp])
            this[kEventTimeStamp] = api.performance?.now();
          return this[kEventTimeStamp];
        }
      });
    } else {
      globalObject[method] = (...args) => {
        return api[method].apply(api, args);
      };
    }
    clock.disposables.push(() => {
      globalObject[method] = originals[method];
    });
  }
  return { clock, api, originals };
}
function inject(globalObject, browserName) {
  const builtins = platformOriginals(globalObject).bound;
  const { clock: controller } = install(globalObject, { browserName });
  controller.resume();
  return {
    controller,
    builtins
  };
}
function asWallTime(n) {
  return n;
}
function shiftTicks(ticks, ms) {
  return ticks + ms;
}
`;class K_{installed=!1;host;constructor(_){this.host=_}async install(_={}){await this.installIfNeeded();let $=_.time!==void 0?P1(_.time):Date.now();await this.record("install",$)}async fastForward(_){await this.installIfNeeded(),await this.record("fastForward",$$(_))}async pauseAt(_){await this.installIfNeeded(),await this.record("pauseAt",P1(_))}async resume(){await this.installIfNeeded(),await this.record("resume")}async runFor(_){await this.installIfNeeded(),await this.record("runFor",$$(_))}async setFixedTime(_){await this.installIfNeeded(),await this.record("setFixedTime",P1(_))}async setSystemTime(_){await this.installIfNeeded(),await this.record("setSystemTime",P1(_))}async record(_,$){let Z=$===void 0?"":`, ${$}`;await this.host.addInitScript(`globalThis.__prClock && globalThis.__prClock.controller.log(${JSON.stringify(_)}, ${Date.now()}${Z})`);let Q=_==="resume"?"resume()":`${_}(${$})`;await this.evaluateInPages(`(async () => { await globalThis.__prClock.controller.${Q}; })()`)}async installIfNeeded(){if(this.installed)return;let _=`(() => {
      const module = {};
      ${_$}
      if (!globalThis.__prClock)
        globalThis.__prClock = module.exports.inject(globalThis, ${JSON.stringify(this.host.browserName())});
    })();`;await this.host.addInitScript(_),await this.evaluateInPages(_),this.installed=!0}async evaluateInPages(_){for(let $ of this.host.pages())await $.evaluate(_)}}function $$(_){if(typeof _==="number"){if(!Number.isFinite(_))throw Error(`Invalid ticks: ${_}`);return _}if(!_)return 0;let $=_.split(":");if($.length>3||!/^(\d\d:){0,2}\d\d?$/.test(_))throw Error("Clock only understands numbers, 'mm:ss' and 'hh:mm:ss'");let Z=0;for(let Q=$.length-1;Q>=0;Q--){let G=parseInt($[Q],10);if(G>=60)throw Error(`Invalid time ${_}`);Z+=G*Math.pow(60,$.length-Q-1)}return Z*1000}function P1(_){if(typeof _==="number")return _;let $=typeof _==="string"?new Date(_):_;if(!Number.isFinite($.getTime()))throw Error(`Invalid date: ${_}`);return $.getTime()}import W_ from"node:fs/promises";import{createReadStream as j2}from"node:fs";import Z$ from"node:path";async function Q$(_,$){return[...(await _.send($,"get_downloads",{since_seq:0},{privileged:!0})).data?.payload??[]].sort((G,Y)=>G.seq-Y.seq)}function C2(_){let $=String(_??"").split(/[\\/\u2044\u2215\u29f8\uff0f\uff3c]/).filter((Q)=>Q.length>0),Z=($[$.length-1]??"").replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,"").trim();while(Buffer.byteLength(Z,"utf8")>255)Z=Array.from(Z).slice(0,-1).join("");if(Z=Z.replace(/^\.+/,(Q)=>"_".repeat(Q.length)).replace(/[. ]+$/,""),/^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i.test(Z))Z=`_${Z}`;if(Z===""||/^_+$/.test(Z))return"download";return Z}class G${final=null;socketPath;sessionId;owner;id;sourceUrl;constructor(_,$,Z,Q,G,Y){this.socketPath=_,this.sessionId=$,this.owner=Z,this.id=Q,this.sourceUrl=G,this.filename=C2(Y)}filename;url(){return this.sourceUrl}suggestedFilename(){return this.filename}page(){return this.owner}async finished(){if(this.final)return this.final;let _=new u(this.socketPath);try{for(;;){let $=await Q$(_,this.sessionId);for(let Z of $){if(Z.kind.download_id!==this.id)continue;let Q=Z.kind.state??"";if(Q==="completed"||Q==="canceled"||Q==="failed")return this.final={state:Q,path:Z.kind.path??null,error:Z.kind.error??null},this.final}if(this.owner.isClosed())throw Error("Target page, context or browser has been closed");await D0(40)}}finally{_.close()}}async path(){let _=await this.finished();if(_.state!=="completed"||!_.path)throw Error(_.error??`download ${_.state}`);return _.path}async saveAs(_){let $=await this.path();await W_.mkdir(Z$.dirname(Z$.resolve(_)),{recursive:!0}),await W_.copyFile($,_)}async failure(){let _=await this.finished();return _.state==="completed"?null:_.error??_.state}async createReadStream(){let _=await this.finished();if(_.state!=="completed"||!_.path)return null;return j2(_.path)}async delete(){let _=await this.finished();if(_.path)await W_.rm(_.path,{force:!0})}async cancel(){if(this.final)return;let _=new u(this.socketPath);try{await _.send(this.sessionId,"cancel_download",{download_id:this.id})}catch{}finally{_.close()}}}class N_{client;timer=null;seen=new Set;busy=!1;registeredAt=Date.now();socketPath;sessionId;owner;onDownload;constructor(_,$,Z,Q){this.socketPath=_,this.sessionId=$,this.owner=Z,this.onDownload=Q,this.client=new u(_),this.timer=setInterval(()=>void this.poll(),50),this.timer.unref?.(),this.poll()}async poll(){let _=this.client;if(!_||this.busy)return;this.busy=!0;try{let $=await Q$(_,this.sessionId),Z=new Map;for(let Q of $){let G=Q.kind.download_id;if(G&&!Z.has(G))Z.set(G,Q)}for(let[Q,G]of Z){if(this.seen.has(Q))continue;if(this.seen.add(Q),G.timestamp_ms<this.registeredAt)continue;this.onDownload(new G$(this.socketPath,this.sessionId,this.owner,Q,G.kind.url??"",G.kind.suggested_filename??"download"))}}catch{}finally{this.busy=!1}}stop(){if(this.timer)clearInterval(this.timer);this.timer=null;let _=this.client;this.client=null,_?.close()}}import{createHash as P2,randomUUID as w2}from"node:crypto";import i0 from"node:fs/promises";import K0 from"node:path";import J$ from"node:zlib";var E2=(()=>{let _=new Uint32Array(256);for(let $=0;$<256;$++){let Z=$;for(let Q=0;Q<8;Q++)Z=(Z&1)!==0?3988292384^Z>>>1:Z>>>1;_[$]=Z>>>0}return _})();function X$(_){let $=4294967295;for(let Z=0;Z<_.length;Z++)$=E2[($^_[Z])&255]^$>>>8;return($^4294967295)>>>0}function A_(_){if(!_||_.includes("\x00"))throw Error(`Invalid ZIP entry path: ${JSON.stringify(_)}`);let $=_.replace(/\\/g,"/");if($.startsWith("/")||/^[A-Za-z]:/.test($))throw Error(`Invalid ZIP entry path (absolute): ${_}`);let Z=$.split("/"),Q=[];for(let G of Z){if(G==="..")throw Error(`Invalid ZIP entry path (traversal): ${_}`);if(G===""||G===".")continue;Q.push(G)}if(Q.length===0)throw Error(`Invalid ZIP entry path (empty): ${_}`);return Q.join("/")}function S2(_){let Z=Math.max(1980,_.getFullYear())-1980<<9|_.getMonth()+1<<5|_.getDate();return{time:_.getHours()<<11|_.getMinutes()<<5|_.getSeconds()>>1,dosDate:Z}}function B_(_){let $=[],Z=[],Q=0,{time:G,dosDate:Y}=S2(new Date);for(let K of _){let N=A_(K.name),V=Buffer.from(N,"utf8"),W=K.data,L=X$(W),T=0,B=W;if(W.length>0){let H=J$.deflateRawSync(W);if(H.length<W.length)T=8,B=H}let z=Buffer.alloc(30);z.writeUInt32LE(67324752,0),z.writeUInt16LE(20,4),z.writeUInt16LE(2048,6),z.writeUInt16LE(T,8),z.writeUInt16LE(G,10),z.writeUInt16LE(Y,12),z.writeUInt32LE(L,14),z.writeUInt32LE(B.length,18),z.writeUInt32LE(W.length,22),z.writeUInt16LE(V.length,26),z.writeUInt16LE(0,28),$.push(z,V,B);let M=Buffer.alloc(46);M.writeUInt32LE(33639248,0),M.writeUInt16LE(20,4),M.writeUInt16LE(20,6),M.writeUInt16LE(2048,8),M.writeUInt16LE(T,10),M.writeUInt16LE(G,12),M.writeUInt16LE(Y,14),M.writeUInt32LE(L,16),M.writeUInt32LE(B.length,20),M.writeUInt32LE(W.length,24),M.writeUInt16LE(V.length,28),M.writeUInt16LE(0,30),M.writeUInt16LE(0,32),M.writeUInt16LE(0,34),M.writeUInt16LE(0,36),M.writeUInt32LE(0,38),M.writeUInt32LE(Q,42),Z.push(M,V),Q+=z.length+V.length+B.length}let J=Buffer.concat(Z),X=Buffer.alloc(22);return X.writeUInt32LE(101010256,0),X.writeUInt16LE(0,4),X.writeUInt16LE(0,6),X.writeUInt16LE(_.length,8),X.writeUInt16LE(_.length,10),X.writeUInt32LE(J.length,12),X.writeUInt32LE(Q,16),X.writeUInt16LE(0,20),Buffer.concat([...$,J,X])}var V_=67108864,w1=268435456;function x2(_){if(_.length<22)throw Error("Invalid ZIP archive: file too short");let $=Math.max(0,_.length-65557),Z=-1;for(let V=_.length-22;V>=$;V--)if(_.readUInt32LE(V)===101010256){let W=_.readUInt16LE(V+20);if(V+22+W===_.length){Z=V;break}}if(Z<0)throw Error("Invalid ZIP archive: End of Central Directory not found");let Q=_.readUInt16LE(Z+10),G=_.readUInt32LE(Z+12),Y=_.readUInt32LE(Z+16);if(Q===65535||G===4294967295||Y===4294967295)throw Error("Unsupported ZIP64 archive");let J=Y+G;if(J>_.length)throw Error("Invalid ZIP archive: Central Directory out of bounds");let X=new Map,K=0,N=Y;for(let V=0;V<Q;V++){if(N+46>J||_.readUInt32LE(N)!==33639248)throw Error(`Invalid ZIP archive: bad Central Directory header at offset ${N}`);let W=_.readUInt16LE(N+10),L=_.readUInt32LE(N+16),T=_.readUInt32LE(N+20),B=_.readUInt32LE(N+24),z=_.readUInt16LE(N+28),M=_.readUInt16LE(N+30),H=_.readUInt16LE(N+32),R=_.readUInt32LE(N+42);if(T===4294967295||B===4294967295||R===4294967295)throw Error("Unsupported ZIP64 entry");let C=N+46+z,f=C+M+H;if(C>J||f>J)throw Error("Invalid ZIP archive: Central Directory entry out of bounds");let c=_.subarray(N+46,C).toString("utf8");if(N=f,c.endsWith("/"))continue;let l=A_(c);if(B>V_)throw Error(`ZIP entry "${l}" exceeds max size (${V_} bytes)`);if(K+B>w1)throw Error(`ZIP archive exceeds max total decompressed size (${w1} bytes)`);if(R+30>_.length||_.readUInt32LE(R)!==67324752)throw Error(`Invalid ZIP archive: bad Local File Header for "${l}"`);let A0=_.readUInt16LE(R+26),W0=_.readUInt16LE(R+28),t=R+30+A0+W0;if(t+T>_.length)throw Error(`Invalid ZIP archive: entry "${l}" data out of bounds`);let S=_.subarray(t,t+T),k;if(W===0)k=Buffer.from(S);else if(W===8)k=J$.inflateRawSync(S,{maxOutputLength:V_});else throw Error(`Unsupported ZIP compression method ${W} for "${l}"`);if(k.length!==B)throw Error(`Invalid ZIP archive: entry "${l}" size mismatch (expected ${B}, got ${k.length})`);if(K+=k.length,K>w1)throw Error(`ZIP archive exceeds max total decompressed size (${w1} bytes)`);if((L!==0||k.length>0)&&X$(k)!==L)throw Error(`ZIP CRC32 mismatch for "${l}"`);X.set(l,k)}return X}function k2(_,$){return E1(_,$)}function T_(_){return/^https?:\/\//i.test(_)}var y2=new Set(["content-encoding","transfer-encoding","content-length","connection","keep-alive","proxy-connection","te","trailer","upgrade"]),b2=new Set([301,302,303,307,308]);function h2(_){let $=_.toLowerCase().split(";")[0].trim();switch($){case"text/html":return"html";case"text/css":return"css";case"text/plain":return"txt";case"text/javascript":case"application/javascript":return"js";case"application/json":return"json";case"application/xml":case"text/xml":return"xml";case"image/png":return"png";case"image/jpeg":return"jpg";case"image/gif":return"gif";case"image/webp":return"webp";case"image/svg+xml":return"svg";case"application/pdf":return"pdf";case"font/woff2":return"woff2";case"font/woff":return"woff";default:if($.endsWith("+json"))return"json";if($.endsWith("+xml"))return"xml";return"bin"}}function g2(_){try{let $=new URL(_),Z=[];return $.searchParams.forEach((Q,G)=>{Z.push({name:G,value:Q})}),Z}catch{return[]}}function f2(_){if(!_)return[];let $=[];for(let Z of _.split(";")){let Q=Z.indexOf("=");if(Q<0)continue;let G=Z.slice(0,Q).trim(),Y=Z.slice(Q+1).trim();if(G)$.push({name:G,value:Y})}return $}function v2(_){let $=[];for(let Z of _){if(Z.name.toLowerCase()!=="set-cookie")continue;for(let Q of Z.value.split(`
`)){let G=Q.split(";")[0]??"",Y=G.indexOf("=");if(Y<0)continue;let J=G.slice(0,Y).trim(),X=G.slice(Y+1).trim();if(J)$.push({name:J,value:X})}}return $}function Y$(_){let $=[];for(let[Z,Q]of Object.entries(_))if(Z.toLowerCase()==="set-cookie"&&Q.includes(`
`)){for(let G of Q.split(`
`))if(G)$.push({name:Z,value:G})}else $.push({name:Z,value:String(Q)});return $}function T1(_,$){let Z=$.toLowerCase();for(let Q of _)if(Q.name.toLowerCase()===Z)return Q.value;return}async function L_(_,$){let Z=K0.dirname(_);await i0.mkdir(Z,{recursive:!0});let Q=K0.join(Z,`${K0.basename(_)}.playright-${process.pid}-${w2()}.tmp`);try{await i0.writeFile(Q,$),await i0.rename(Q,_)}catch(G){throw await i0.unlink(Q).catch(()=>{return}),G}}function z_(_){try{let $=new URL(_);$.hash="";let Z=$.toString(),Q=`${$.origin}${$.pathname}`,Y=[...$.searchParams.entries()].sort((J,X)=>J[0]===X[0]?J[1]<X[1]?-1:J[1]>X[1]?1:0:J[0]<X[0]?-1:1).map(([J,X])=>`${J}=${X}`).join("&");return{withoutHash:Z,base:Q,sortedQuery:Y}}catch{let $=_.split("#")[0]??_,[Z,Q=""]=$.split("?");return{withoutHash:$,base:Z,sortedQuery:Q}}}function m2(_,$,Z){let Q=_??"",G=Z?.text??"";if(!Q&&!G)return!0;if(Q===G)return!0;if(!Q||!G)return!1;let Y=($??Z?.mimeType??"").toLowerCase();if(Y.includes("application/x-www-form-urlencoded")){let J=[...new URLSearchParams(Q).entries()].sort().map((K)=>`${K[0]}=${K[1]}`).join("&"),X=[...new URLSearchParams(G).entries()].sort().map((K)=>`${K[0]}=${K[1]}`).join("&");if(J===X)return!0}if(Y.includes("application/json"))try{if(JSON.stringify(JSON.parse(Q))===JSON.stringify(JSON.parse(G)))return!0}catch{}return!1}function u2(_,$){let Z=new Map;for(let[G,Y]of Object.entries(_))Z.set(G.toLowerCase(),Y);let Q=0;for(let G of $){let Y=G.name.toLowerCase(),J=Z.get(Y);if(J!==void 0&&J===G.value)Q+=1}return Q}class A1{harPath;harDir;entries;parsedUrls;zipFiles;notFound;usedIndices=new Set;constructor(_,$,Z,Q){this.harPath=_,this.harDir=K0.dirname(_),this.entries=$,this.parsedUrls=$.map((G)=>z_(G.request?.url??"")),this.zipFiles=Z,this.notFound=Q}static async create(_,$){let Z=K0.resolve(_),Q=await i0.readFile(Z),G=null,Y;if(Z.toLowerCase().endsWith(".zip")||Q.length>=4&&Q[0]===80&&Q[1]===75&&Q[2]===3&&Q[3]===4){G=x2(Q);let N=G.get("har.har");if(!N){for(let[V,W]of G.entries())if(V.toLowerCase().endsWith(".har")){N=W;break}}if(!N)throw Error(`No .har file found inside ZIP archive: ${Z}`);Y=N.toString("utf8")}else Y=Q.toString("utf8");let X;try{X=JSON.parse(Y)}catch(N){throw Error(`Failed to parse HAR file "${Z}": ${N instanceof Error?N.message:String(N)}`)}let K=Array.isArray(X?.log?.entries)?X.log.entries:[];return new A1(Z,K,G,$?.notFound??"abort")}findMatchingEntryIndex(_,$,Z,Q){let G=z_(_),Y=$.toUpperCase(),J=Object.entries(Z).find(([L])=>L.toLowerCase()==="content-type")?.[1],X=[];for(let L=0;L<this.entries.length;L++){let T=this.entries[L];if(!T?.request)continue;if((T.request.method??"GET").toUpperCase()!==Y)continue;let B=this.parsedUrls[L];if(B.base!==G.base)continue;if(B.sortedQuery!==G.sortedQuery)continue;if(Y!=="GET"&&Y!=="HEAD"){if(!m2(Q,J,T.request.postData))continue}let z=B.withoutHash===G.withoutHash,M=u2(Z,T.request.headers??[]);X.push({index:L,exactUrl:z,headerScore:M})}if(X.length===0)return-1;let N=X.some((L)=>L.exactUrl)?X.filter((L)=>L.exactUrl):X,V=-1;for(let L of N)if(L.headerScore>V)V=L.headerScore;let W=N.filter((L)=>L.headerScore===V);for(let L of W)if(!this.usedIndices.has(L.index))return this.usedIndices.add(L.index),L.index;return W[W.length-1].index}lookupWithRedirects(_,$,Z,Q){let G=_,Y=$.toUpperCase(),J=Q,X=null,K=new Set;for(let N=0;N<20;N++){let V=`${Y} ${z_(G).withoutHash}`;if(K.has(V))return X;K.add(V);let W=this.findMatchingEntryIndex(G,Y,Z,J);if(W<0)return X;let L=this.entries[W];X=L;let T=L.response?.status??0;if(!b2.has(T))return L;let B=T1(L.response?.headers??[],"location")||L.response?.redirectURL||"";if(!B)return L;let z;try{z=new URL(B,G).toString()}catch{return L}if((T===301||T===302)&&Y==="POST"||T===303&&Y!=="GET"&&Y!=="HEAD")Y="GET",J=null;G=z}return X}async resolveResponseBody(_){if(!_)return Buffer.alloc(0);if(typeof _._file==="string"&&_._file.length>0){let $=A_(_._file);if(this.zipFiles){let G=this.zipFiles.get($);if(!G)throw Error(`HAR ZIP archive "${this.harPath}" is missing attached file "${$}"`);return G}let Z=K0.resolve(this.harDir,$),Q=this.harDir.endsWith(K0.sep)?this.harDir:this.harDir+K0.sep;if(!Z.startsWith(Q))throw Error(`Invalid HAR external file path: ${_._file}`);return await i0.readFile(Z)}if(typeof _.text==="string"){if(_.encoding==="base64")return Buffer.from(_.text,"base64");return Buffer.from(_.text,"utf8")}return Buffer.alloc(0)}async handleRoute(_,$){let Z=$.url();if(!T_(Z)){await _.fallback();return}let Q=this.lookupWithRedirects(Z,$.method(),$.headers(),$.postData());if(!Q){if(this.notFound==="fallback")await _.fallback();else await _.abort();return}let G=Q.response;if(!G||G._failureText||G.status<=0){await _.abort();return}let Y={};for(let K of G.headers??[]){let N=K.name.toLowerCase();if(y2.has(N))continue;if(N in Y)Y[N]=N==="set-cookie"?`${Y[N]}
${K.value}`:`${Y[N]}, ${K.value}`;else Y[N]=K.value}let J=G.content?.mimeType;if(!("content-type"in Y)&&J&&J!=="x-unknown")Y["content-type"]=J;let X=await this.resolveResponseBody(G.content);await _.fulfill({status:G.status,headers:Y,body:X})}}class s0{targetPath;mode;contentMode;urlFilter;browserName;items=[];pendingCaptures=new Set;flushPromise=null;constructor(_){this.targetPath=K0.resolve(_.path),this.mode=_.mode,this.contentMode=_.content,this.urlFilter=_.urlFilter,this.browserName=_.browserName??"chromium"}static fromRecordHarOptions(_,$,Z){let Q=$?K0.resolve($,_.path):K0.resolve(_.path),G=Q.toLowerCase().endsWith(".zip"),Y=_.omitContent?"omit":_.content??(G?"attach":"embed");return new s0({path:Q,mode:_.mode??"full",content:Y,urlFilter:_.urlFilter,browserName:Z})}static fromRouteUpdateOptions(_,$,Z){let Q=K0.resolve(_),G=Q.toLowerCase().endsWith(".zip"),Y=$?.updateContent??(G?"attach":"embed");return new s0({path:Q,mode:$?.updateMode??"minimal",content:Y,urlFilter:$?.url,browserName:Z})}buildEntry(_){let $=Y$(_.requestHeaders),Z=Y$(_.responseHeaders),Q=T1($,"content-type")??"",Y=(T1(Z,"content-type")??"application/octet-stream").split(";")[0].trim()||"application/octet-stream",J=T1(Z,"location")??"",X=this.mode==="minimal",K=_.body?_.body.length:0,N=_.postData?Buffer.byteLength(_.postData,"utf8"):0,V={method:_.method.toUpperCase(),url:_.url,httpVersion:"HTTP/1.1",cookies:X?[]:f2(T1($,"cookie")),headers:$,queryString:g2(_.url),headersSize:-1,bodySize:_.postData?N:-1};if(_.postData!==null&&_.postData!==void 0&&_.postData.length>0)V.postData={mimeType:Q||"application/octet-stream",text:_.postData};let W={status:_.status,statusText:_.statusText,httpVersion:"HTTP/1.1",cookies:X?[]:v2(Z),headers:Z,content:{size:K,mimeType:Y},redirectURL:J,headersSize:-1,bodySize:X?-1:K};return{entry:{startedDateTime:_.startedDateTime,time:X?-1:_.time,request:V,response:W,cache:{},timings:X?{send:-1,wait:-1,receive:-1}:{send:0,wait:_.time,receive:0}},body:_.body,mimeType:Y}}async handleUpdateRoute(_,$){let Z=$.url();if(!T_(Z)){await _.fallback();return}let Q=Date.now(),G=new Date(Q).toISOString(),Y;try{Y=await _.fetch()}catch{await _.abort();return}let J=Buffer.from(await Y.body()),X=Math.max(0,Date.now()-Q),K=this.buildEntry({startedDateTime:G,time:X,url:Z,method:$.method(),requestHeaders:$.headers(),postData:$.postData(),status:Y.status(),statusText:Y.statusText(),responseHeaders:Y.headers(),body:J});this.items.push(K),await _.fulfill({response:Y,body:J})}recordResponseEvent(_){let $=_.url();if(!T_($))return;if(this.urlFilter&&!k2($,this.urlFilter))return;let Z=_.request(),Q=new Date().toISOString(),G=this.buildEntry({startedDateTime:Q,time:0,url:$,method:Z.method(),requestHeaders:Z.headers(),postData:Z.postData(),status:_.status(),statusText:_.statusText(),responseHeaders:_.headers()});if(this.items.push(G),this.contentMode!=="omit"){let Y=_.body().then((J)=>{let X=Buffer.from(J);if(G.body=X,G.entry.response.content.size=X.length,this.mode==="full")G.entry.response.bodySize=X.length}).catch(()=>{}).finally(()=>{this.pendingCaptures.delete(Y)});this.pendingCaptures.add(Y)}}async flush(){if(this.flushPromise)return this.flushPromise;return this.flushPromise=this.writeArchive(),this.flushPromise}async writeArchive(){if(this.pendingCaptures.size>0)await Promise.race([Promise.allSettled([...this.pendingCaptures]),new Promise((Y)=>setTimeout(Y,5000))]);let _=this.targetPath.toLowerCase().endsWith(".zip"),$=new Map,Z=[];for(let Y of this.items){let J=Y.body,X=Y.entry.response.content;if(this.contentMode==="omit"||!J)X.size=J?J.length:0,delete X.text,delete X.encoding,delete X._file;else if(this.contentMode==="attach"){if(X.size=J.length,J.length>0){let K=P2("sha1").update(J).digest("hex"),N=h2(Y.mimeType),V=`${K}.${N}`;X._file=V,delete X.text,delete X.encoding,$.set(V,J)}}else{X.size=J.length,delete X._file;let N=F1(Y.mimeType)&&!J.includes(0)?J.toString("utf8"):null;if(N!==null&&Buffer.from(N,"utf8").equals(J))X.text=N,delete X.encoding;else X.text=J.toString("base64"),X.encoding="base64"}Z.push(Y.entry)}let Q={version:"1.2",creator:{name:"PlayRight",version:"0.3.15"},...this.mode==="full"?{browser:{name:this.browserName,version:""}}:{},entries:Z},G=JSON.stringify({log:Q},null,2);if(_){let Y=[{name:"har.har",data:Buffer.from(G,"utf8")}];for(let[X,K]of $.entries())Y.push({name:X,data:K});let J=B_(Y);await L_(this.targetPath,J)}else{let Y=K0.dirname(this.targetPath);await i0.mkdir(Y,{recursive:!0});for(let[J,X]of $.entries())await L_(K0.join(Y,J),X);await L_(this.targetPath,G)}}}import{createHash as c2,randomUUID as n2}from"node:crypto";import o0 from"node:fs/promises";import S1 from"node:path";var K$=new Set(["page.goto","page.reload","page.goBack","page.goForward","page.setContent","page.setViewportSize","page.fill","page.dragAndDrop","locator.click","locator.dblclick","locator.fill","locator.clear","locator.press","locator.pressSequentially","locator.selectOption","locator.check","locator.uncheck","locator.setChecked","locator.hover","locator.tap","locator.dragTo","locator.setInputFiles","frame.goto"]),d2=2097152,W$=524288,l2=1024,N$=2048,p2=2048,i2=100,s2=100,o2=67108864,a2=100,V$=2500,r2=400,t2=Symbol.for("playright.LocatorImpl");function e2(_){if(typeof _!=="object"||_===null)return null;let $=_;if($[t2]!==!0)return null;if(typeof $.sessionId==="string"&&$.chain!==void 0&&typeof $.client==="object"&&$.client!==null&&typeof $.client.send==="function")return _;return null}function _6(_){if(typeof _!=="object"||_===null)return;let $=_;if(typeof $.x!=="number"||typeof $.y!=="number"||typeof $.width!=="number"||typeof $.height!=="number")return;if(!Number.isFinite($.x)||!Number.isFinite($.y)||!Number.isFinite($.width)||!Number.isFinite($.height)||$.width<=0||$.height<=0)return;return{x:Math.round($.x*100)/100,y:Math.round($.y*100)/100,width:Math.round($.width*100)/100,height:Math.round($.height*100)/100}}function c0(_){return z1(_,"REDACTED")}function L$(_,$){let Z=z0(_);return Z.length>$?`${Z.slice(0,$)}…`:Z}function z$(_,$,Z){if(_.resources.has($))return!0;if(_.resourceBytes+Z.length>o2)return!1;return _.resources.set($,Z),_.resourceBytes+=Z.length,!0}var $6=new Set(["AREA","BASE","BR","COL","EMBED","HR","IMG","INPUT","LINK","META","PARAM","SOURCE","TRACK","WBR"]);function Z6(_){let $=["HTML",{}],Z=[$],Q=/<!--[\s\S]*?-->|<\/([A-Za-z][A-Za-z0-9:-]*)\s*>|<([A-Za-z][A-Za-z0-9:-]*)((?:\s+[^<>'"=]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'=<>`]+))?)*)\s*(\/?)>/g,G=/([^\s=/>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g,Y=2000,J=0,X=0,K,N=!1;while((K=Q.exec(_))!==null&&J<2000){if(K.index>X){let H=_.slice(X,K.index);if(H.trim())Z[Z.length-1].push(H.length>2000?H.slice(0,2000):H)}if(X=Q.lastIndex,K[0].startsWith("<!--"))continue;let W=K[1];if(W){let H=W.toUpperCase();for(let R=Z.length-1;R>=1;R--)if(Z[R][0]===H){Z.length=R;break}continue}let L=K[2]?.toUpperCase();if(!L)continue;let T=K[3]??"",B=K[4]==="/"||$6.has(L),z={};if(T){G.lastIndex=0;let H;while((H=G.exec(T))!==null){let R=H[1];if(!R||R==="/")continue;z[R]=H[2]??H[3]??H[4]??""}}if(L==="HTML"&&!N){N=!0,$[1]=z;continue}let M=[L,z];if(Z[Z.length-1].push(M),J++,!B&&Z.length<64)Z.push(M)}if(X<_.length&&J<2000){let V=_.slice(X);if(V.trim())Z[Z.length-1].push(V.length>2000?V.slice(0,2000):V)}if($.length<=2)return["HTML",{},_];return $}function T$(_){return c2("sha1").update(_).digest("hex")}function Q6(_){if(_.length>=4&&_[0]===137&&_[1]===80&&_[2]===78&&_[3]===71)return"png";if(_.length>=12&&_[0]===82&&_[1]===73&&_[2]===70&&_[3]===70&&_[8]===87&&_[9]===69&&_[10]===66&&_[11]===80)return"webp";return"jpeg"}function A$(_){if(!_)return[];let $=[];for(let Z of _.split(`
`)){let Q=Z.trim();if(!Q.startsWith("at "))continue;if(Q.includes("node:internal/")||Q.includes("/packages/test/src/")||Q.includes("/packages/test/dist/"))continue;let G,Y=Q.slice(3).trim(),J=Y.lastIndexOf("(");if(J>=0&&Y.endsWith(")"))G=Y.slice(0,J).trim()||void 0,Y=Y.slice(J+1,-1).trim();if(Y.startsWith("file://"))try{Y=new URL(Y).pathname}catch{}let X=Y.match(/^(.*?):(\d+):(\d+)$/);if(!X)continue;let K=X[1].split("?")[0];if(!K||K.startsWith("node:"))continue;if($.push({file:K,line:Number(X[2]),column:Number(X[3]),...G?{function:G}:{}}),$.length>=15)break}return $}function I$(_){let $=_.indexOf(".");if($<0)return{cls:"Tracing",method:_};let Z=_.slice(0,$),Q=_.slice($+1);return{cls:Z.length>0?Z[0].toUpperCase()+Z.slice(1):"Page",method:Q}}function j0(_,$=0){if(_===null||_===void 0)return _;if(typeof _==="boolean"||typeof _==="number")return _;if(typeof _==="string"){let Z=z0(_);return Z.length>500?`${Z.slice(0,500)}…`:Z}if(_ instanceof RegExp)return _.toString();if(typeof _==="function")return"[Function]";if(Buffer.isBuffer(_)||ArrayBuffer.isView(_))return`[Buffer ${_.byteLength} bytes]`;if($>=2)return"[Object]";if(Array.isArray(_))return _.slice(0,10).map((Z)=>j0(Z,$+1));if(typeof _==="object"){let Z={},Q=0;for(let[G,Y]of Object.entries(_)){if(Q>=12)break;if(Y===void 0||typeof Y==="function")continue;Z[G]=j0(Y,$+1),Q++}return Z}return String(_)}function G6(_){let $={};if(_.locator)$.selector=_.locator;let Z=_.args;if(!Z||Z.length===0)return $;let{method:Q}=I$(_.name);if(Q==="goto"&&typeof Z[0]==="string"){if($.url=c0(Z[0]),Z[1]&&typeof Z[1]==="object")Object.assign($,j0(Z[1]));return $}if((Q==="fill"||Q==="pressSequentially")&&typeof Z[0]==="string"){if(_.name==="page.fill"&&typeof Z[1]==="string")$.selector=Z[0],$.value=H_.test(Z[0])?"[REDACTED]":j0(Z[1]);else{let G=_.locator??"";$.value=H_.test(G)?"[REDACTED]":j0(Z[0])}return $}if(Q==="press"&&typeof Z[0]==="string")return $.key=Z[0],$;if(Q==="waitForTimeout"&&typeof Z[0]==="number")return $.timeout=Z[0],$;if(Q==="setViewportSize"&&Z[0]&&typeof Z[0]==="object")return $.viewport=j0(Z[0]),$;if(Q==="evaluate")return $.expression=typeof Z[0]==="function"?j0(Z[0].toString()):j0(Z[0]),$;if(Z.length===1&&typeof Z[0]==="object"&&Z[0]!==null&&!Array.isArray(Z[0])&&!(Z[0]instanceof RegExp))Object.assign($,j0(Z[0]));else if(Z.length>0){let G=Z.slice(0,4).map((Y)=>j0(Y)).filter((Y)=>Y!==void 0);if(G.length>0)$.args=G}return $}function B$(_){if(_ instanceof Error)return{name:_.name||"Error",message:z0(_.message||String(_)),..._.stack?{stack:z0(_.stack)}:{}};return{name:"Error",message:z0(String(_))}}function M_(_){return Object.entries(_).map(([$,Z])=>({name:$,value:R$.has($.toLowerCase())?"[REDACTED]":String(Z)}))}function M$(_){try{let $=new URL(_),Z=[];return $.searchParams.forEach((Q,G)=>{Z.push({name:G,value:O$(G)?"[REDACTED]":Q})}),Z}catch{return[]}}async function Y6(_,$){let Z=S1.resolve(_),Q=S1.dirname(Z);await o0.mkdir(Q,{recursive:!0});let G=S1.join(Q,`${S1.basename(Z)}.playright-${process.pid}-${n2()}.tmp`);try{await o0.writeFile(G,$,{mode:384}),await o0.chmod(G,384).catch(()=>{return}),await o0.rename(G,Z)}catch(Y){throw await o0.unlink(G).catch(()=>{return}),Y}}class D_{host;started=!1;captureScreenshots=!1;captureSnapshots=!1;captureSources=!1;chunk=null;groupSeq=1;unsubscribeContextEvents=null;pendingCaptures=new Set;activeCallIds=new Map;apiObserver={onBefore:(_)=>{this.handleApiBefore(_)},onAfter:(_,$,Z)=>{this.handleApiAfter(_,$,Z)}};constructor(_){this.host=_}isActive(){return this.started}async start(_){if(this.started)throw Error("Tracing has been already started");this.started=!0,this.captureScreenshots=Boolean(_?.screenshots),this.captureSnapshots=Boolean(_?.snapshots),this.captureSources=Boolean(_?.sources),this.subscribeAll(),this.beginChunk({name:_?.name,title:_?.title})}async startChunk(_){if(!this.started)throw Error("Must start tracing before starting a new chunk");this.beginChunk(_)}async stopChunk(_){if(!this.started)throw Error("Tracing is not started");let $=this.chunk;if(!$)return;if(_?.path)await this.flushAndWriteChunk($,_.path);this.chunk=null,this.activeCallIds.clear()}async stop(_){if(!this.started)return;try{if(this.chunk&&_?.path)await this.flushAndWriteChunk(this.chunk,_.path)}finally{this.chunk=null,this.activeCallIds.clear(),this.started=!1,this.unsubscribeAll()}}async group(_,$){let Z=this.chunk;if(!this.started||!Z)return;let Q=`group@${this.groupSeq++}`,G=Z.groupStack.length>0?Z.groupStack[Z.groupStack.length-1]:void 0,Y=$?.location?[{file:$.location.file,line:$.location.line??1,column:$.location.column??1}]:A$(Error().stack);if(this.captureSources)for(let J of Y)Z.sourceFiles.add(J.file);Z.groupStack.push(Q),Z.traceEvents.push({type:"before",callId:Q,...G?{parentId:G}:{},startTime:performance.now(),class:"Tracing",method:"tracingGroup",apiName:_,title:_,params:{},...Y.length>0?{stack:Y}:{}})}async groupEnd(){let _=this.chunk;if(!this.started||!_||_.groupStack.length===0)return;let $=_.groupStack.pop();_.traceEvents.push({type:"after",callId:$,endTime:performance.now()})}dispose(){this.chunk=null,this.activeCallIds.clear(),this.started=!1,this.unsubscribeAll()}beginChunk(_){let Z=this.host.pagesForTrace()[0]?.viewportSize()??{width:1280,height:720},Q=Date.now(),G=performance.now(),Y={type:"context-options",version:7,origin:"library",browserName:this.host.engineName,platform:process.platform,wallTime:Q,monotonicTime:G,sdkLanguage:"javascript",..._?.title?{title:_.title}:{},options:{viewport:Z}};this.chunk={name:_?.name,title:_?.title,wallTime:Q,monotonicTime:G,traceEvents:[Y],networkEvents:[],resources:new Map,resourceBytes:0,sourceFiles:new Set,groupStack:[],screenshotCount:0,snapshotCount:0,lastCaptureAt:0},this.activeCallIds.clear()}subscribeAll(){H$(this.apiObserver),this.unsubscribeContextEvents=this.host.subscribeTraceEvents({onConsole:(_)=>this.recordConsole(_),onPageError:(_)=>this.recordPageError(_),onResponse:(_)=>this.recordResponse(_),onRequestFailed:(_)=>this.recordRequestFailed(_)})}unsubscribeAll(){if(D$(this.apiObserver),this.unsubscribeContextEvents)this.unsubscribeContextEvents(),this.unsubscribeContextEvents=null}handleApiBefore(_){let $=this.chunk;if(!this.started||!$)return;if(_.target!==void 0&&!this.host.ownsTarget(_.target))return;let{cls:Z,method:Q}=I$(_.name),G=$.groupStack.length>0?$.groupStack[$.groupStack.length-1]:void 0,Y=A$(_.stack);if(this.captureSources)for(let B of Y)$.sourceFiles.add(B.file);let J=this.host.pageIdForTarget(_.target)??this.defaultPageId(),X=G6(_),K=this.pickPage(J),N=K?c0(K.url()):"",V=_.locator?z0(_.locator):void 0,W=typeof X.selector==="string"&&X.selector?z0(X.selector):V,L,T=K$.has(_.name)?e2(_.target):null;if(T&&(this.captureScreenshots||this.captureSnapshots)){L=this.probeLocatorMetadata(T);let B=L.then(()=>{return},()=>{return});this.pendingCaptures.add(B),B.finally(()=>{this.pendingCaptures.delete(B)})}this.activeCallIds.set(_.callId,{pageId:J,apiName:_.name,probe:L}),$.traceEvents.push({type:"before",callId:_.callId,...G?{parentId:G}:{},startTime:_.startTime,class:Z,method:Q,apiName:_.name,params:X,...V?{locator:V}:{},...W?{selector:W}:{},...N?{pageUrl:N}:{},...J?{pageId:J}:{},...Y.length>0?{stack:Y}:{}})}handleApiAfter(_,$,Z){let Q=this.chunk;if(!this.started||!Q)return;let G=this.activeCallIds.get(_.callId);if(!G)return;this.activeCallIds.delete(_.callId);let Y=this.pickPage(G.pageId),J=Y?c0(Y.url()):"",X={type:"after",callId:_.callId,endTime:$,...J?{pageUrl:J}:{}};if(Z!==void 0)X.error=B$(Z);if(Q.traceEvents.push(X),G.probe){let N=G.probe.then((V)=>{if(V.box)X.box=V.box;if(V.domSnippet)X.domSnippet=V.domSnippet;if(V.ariaSnapshot)X.ariaSnapshot=V.ariaSnapshot}).catch(()=>{return});this.pendingCaptures.add(N),N.finally(()=>{this.pendingCaptures.delete(N)})}if((this.captureScreenshots||this.captureSnapshots)&&(K$.has(_.name)||Z!==void 0)){let N=performance.now();if(Z!==void 0||N-Q.lastCaptureAt>=a2)Q.lastCaptureAt=N,this.scheduleCapture(Q,_.callId,G.pageId,G.probe)}}async probeLocatorMetadata(_){let $=(N)=>Promise.race([N.catch(()=>null),new Promise((V)=>{setTimeout(()=>V(null),r2).unref?.()})]),Z=$(_.client.send(_.sessionId,"locator_query",{locator:_.chain,query:{query:"bounding_box"},timeout_ms:0}).then((N)=>_6(N.data?.payload))),Q=this.captureSnapshots?$(_.client.send(_.sessionId,"locator_query",{locator:_.chain,query:{query:"evaluate",expression:'(el) => (el && typeof el.outerHTML === "string" ? el.outerHTML.slice(0, 1024) : "")',arg:null},timeout_ms:0}).then((N)=>{let V=N.data?.payload;return typeof V?.__pr_val==="string"&&V.__pr_val?L$(V.__pr_val,l2):void 0})):Promise.resolve(null),G=this.captureSnapshots?$(_.client.send(_.sessionId,"locator_query",{locator:_.chain,query:{query:"aria_snapshot"},timeout_ms:0}).then((N)=>typeof N.data?.payload==="string"&&N.data.payload?L$(N.data.payload,p2):void 0)):Promise.resolve(null),[Y,J,X]=await Promise.all([Z,Q,G]),K={};if(Y)K.box=Y;if(J)K.domSnippet=J;if(X)K.ariaSnapshot=X;return K}defaultPageId(){let _=this.host.pagesForTrace();return _.length>0?`page@${_[0].sessionId}`:"page@1"}pickPage(_){let $=this.host.pagesForTrace().filter((Z)=>!Z.isClosed());if($.length===0)return null;if(_){let Z=$.find((Q)=>`page@${Q.sessionId}`===_);if(Z)return Z}return $[0]}scheduleCapture(_,$,Z,Q){let G=this.captureStateForChunk(_,$,Z,Q).catch(()=>{return});this.pendingCaptures.add(G),G.finally(()=>{this.pendingCaptures.delete(G)})}async captureStateForChunk(_,$,Z,Q){if(this.chunk!==_)return;let G=this.pickPage(Z);if(!G||G.isClosed())return;let Y=`page@${G.sessionId}`,J=G.viewportSize()??{width:1280,height:720},X=Q?await Q.catch(()=>({})):void 0;if(this.captureScreenshots&&_.screenshotCount<i2){let K=await G.captureTraceScreenshot().catch(()=>null);if(K&&K.length>0&&this.chunk===_){let N=Q6(K),V=`${T$(K)}.${N}`;if(z$(_,`resources/${V}`,K))_.screenshotCount++,_.traceEvents.push({type:"screencast-frame",pageId:Y,callId:$,sha1:V,width:J.width,height:J.height,timestamp:performance.now(),frameSwapWallTime:Date.now(),...X?.box?{box:X.box}:{}})}}if(this.captureSnapshots&&_.snapshotCount<s2){let K=await G.captureTraceHtml().catch(()=>null);if(typeof K==="string"&&this.chunk===_){let N=K.length>W$?K.slice(0,W$):K,V=z0(N),W=V.length>N$?`${V.slice(0,N$)}…`:V;_.snapshotCount++,_.traceEvents.push({type:"frame-snapshot",snapshot:{callId:$,snapshotName:`after@${$}`,pageId:Y,frameId:`frame@${G.sessionId}`,frameUrl:c0(G.url()),doctype:"html",html:Z6(V),viewport:J,timestamp:performance.now(),resourceOverrides:[],...W?{domSnippet:W}:{},...X?.ariaSnapshot?{ariaSnapshot:X.ariaSnapshot}:{}}})}}}recordConsole(_){let $=this.chunk;if(!this.started||!$)return;let Z=_.location();$.traceEvents.push({type:"console",time:performance.now(),messageType:_.type(),text:z0(_.text()),location:{url:c0(Z?.url??""),lineNumber:Z?.lineNumber??0,columnNumber:Z?.columnNumber??0},pageId:this.defaultPageId()})}recordPageError(_){let $=this.chunk;if(!this.started||!$)return;$.traceEvents.push({type:"event",time:performance.now(),class:"Page",method:"pageError",params:{error:{error:B$(_)}},pageId:this.defaultPageId()})}recordResponse(_){let $=this.chunk;if(!this.started||!$)return;let Z=_.request(),Q=M_(Z.headers()),G=M_(_.headers()),Y=G.find((K)=>K.name.toLowerCase()==="content-type")?.value?.split(";")[0]?.trim()||"application/octet-stream",J=G.find((K)=>K.name.toLowerCase()==="content-length")?.value,X=J?Number.parseInt(J,10)||0:0;$.networkEvents.push({type:"resource-snapshot",snapshot:{pageref:this.defaultPageId(),startedDateTime:new Date().toISOString(),time:0,request:{method:Z.method(),url:c0(Z.url()),httpVersion:"HTTP/1.1",cookies:[],headers:Q,queryString:M$(Z.url()),headersSize:-1,bodySize:Z.postData()?Buffer.byteLength(Z.postData(),"utf8"):0},response:{status:_.status(),statusText:_.statusText(),httpVersion:"HTTP/1.1",cookies:[],headers:G,content:{size:X,mimeType:Y},redirectURL:c0(G.find((K)=>K.name.toLowerCase()==="location")?.value??""),headersSize:-1,bodySize:X},cache:{},timings:{send:0,wait:0,receive:0},_monotonicTime:performance.now()}})}recordRequestFailed(_){let $=this.chunk;if(!this.started||!$)return;let Z=M_(_.headers()),Q=_.failure()?.errorText??"net::ERR_FAILED";$.networkEvents.push({type:"resource-snapshot",snapshot:{pageref:this.defaultPageId(),startedDateTime:new Date().toISOString(),time:0,request:{method:_.method(),url:c0(_.url()),httpVersion:"HTTP/1.1",cookies:[],headers:Z,queryString:M$(_.url()),headersSize:-1,bodySize:_.postData()?Buffer.byteLength(_.postData(),"utf8"):0},response:{status:-1,statusText:"",httpVersion:"HTTP/1.1",cookies:[],headers:[],content:{size:-1,mimeType:"x-unknown"},redirectURL:"",headersSize:-1,bodySize:-1,_failureText:Q},cache:{},timings:{send:0,wait:0,receive:0},_monotonicTime:performance.now()}})}async flushAndWriteChunk(_,$){for(let K of this.host.pagesForTrace())if(!K.isClosed())await K.flushTelemetryForTrace().catch(()=>{return});if(this.pendingCaptures.size>0)await Promise.race([Promise.allSettled([...this.pendingCaptures]),new Promise((K)=>setTimeout(K,V$))]);let Z=this.captureScreenshots&&_.screenshotCount===0,Q=this.captureSnapshots&&_.snapshotCount===0;if(Z||Q)await Promise.race([this.captureStateForChunk(_,"final@0",this.defaultPageId()).catch(()=>{return}),new Promise((K)=>setTimeout(K,V$))]);while(_.groupStack.length>0){let K=_.groupStack.pop();_.traceEvents.push({type:"after",callId:K,endTime:performance.now()})}if(this.captureSources&&_.sourceFiles.size>0)for(let K of _.sourceFiles)try{let N=await o0.stat(K);if(!N.isFile()||N.size>d2)continue;let V=await o0.readFile(K),W=`resources/src@${T$(K)}.txt`;z$(_,W,V)}catch{}let G=_.traceEvents.map((K)=>JSON.stringify(K)).join(`
`)+`
`,Y=_.networkEvents.length>0?_.networkEvents.map((K)=>JSON.stringify(K)).join(`
`)+`
`:"",J=[{name:"trace.trace",data:Buffer.from(G,"utf8")},{name:"trace.network",data:Buffer.from(Y,"utf8")}];for(let[K,N]of _.resources.entries())J.push({name:K,data:N});let X=B_(J);await Y6($,X)}}var J6="iframe, frame",X6=`(() => {
  const dt = document.doctype;
  const prefix = dt ? new XMLSerializer().serializeToString(dt) + '\\n' : '';
  return prefix + (document.documentElement ? document.documentElement.outerHTML : '');
})()`;class a0{frameId;snapshot;detached=!1;childList=[];parent;isMain;tree;constructor(_,$,Z,Q,G){this.tree=_,this.frameId=$,this.parent=Z,this.isMain=Q,this.snapshot=G}update(_){if(_.url!==void 0&&(_.url!==""||this.snapshot.url===""))this.snapshot.url=_.url;if(_.name!==void 0&&(_.name!==""||this.snapshot.name===""))this.snapshot.name=_.name}page(){return this.tree.host.page()}url(){return this.snapshot.url}name(){return this.snapshot.name}parentFrame(){return this.parent}childFrames(){return[...this.childList]}isDetached(){return this.detached}assertAttached(_){if(this.detached)throw Error(`frame.${_}: Frame was detached`)}async title(){if(this.assertAttached("title"),this.isMain)return this.page().title();let _=await this.evaluate("document.title");return typeof _==="string"?_:""}async content(){if(this.assertAttached("content"),this.isMain&&!this.frameId)return this.page().content();let _=await this.evaluate(X6);return typeof _==="string"?_:""}async evaluate(_,$){if(this.assertAttached("evaluate"),$!==void 0&&k1($))return await y1(this.tree.host.handleHost(),_,$,this.isMain?void 0:this.frameId);if(this.isMain&&!this.frameId)return await this.page().evaluate(_,$);let Z=typeof _==="function"?`(${r0(_.toString())})(${$!==void 0?R0($):""})`:$!==void 0?`(${_})(${R0($)})`:_,Q=typeof _==="function"||$!==void 0||!/[;{}]/.test(Z),G=Q?`(async () => { const __v = await (${Z}); return __v === undefined ? { __pr_undef: true } : { __pr_val: __v }; })()`:Z,Y=await this.tree.host.evalInFrame(this.frameId,G,!0,this.tree.host.defaultTimeout());if(Q&&Y&&typeof Y==="object"){if("__pr_undef"in Y)return;if("__pr_val"in Y)return Y.__pr_val}return Y}async evaluateHandle(_,$){return this.assertAttached("evaluateHandle"),b1(this.tree.host.handleHost(),_,$,this.isMain?void 0:this.frameId)}async $(_){return this.assertAttached("$"),h1(this.tree.host.handleHost(),_,{frameId:this.isMain?void 0:this.frameId})}async $$(_){return this.assertAttached("$$"),g1(this.tree.host.handleHost(),_,{frameId:this.isMain?void 0:this.frameId})}async $eval(_,$,Z){return this.assertAttached("$eval"),f1(this.tree.host.handleHost(),_,$,Z,{frameId:this.isMain?void 0:this.frameId})}async $$eval(_,$,Z){return this.assertAttached("$$eval"),v1(this.tree.host.handleHost(),_,$,Z,{frameId:this.isMain?void 0:this.frameId})}async waitForSelector(_,$){return this.assertAttached("waitForSelector"),m1(this.tree.host.handleHost(),_,$,{frameId:this.isMain?void 0:this.frameId})}async goto(_,$){if(this.assertAttached("goto"),this.isMain)return await this.page().goto(_,$);let Z=$?.timeout??this.tree.host.defaultTimeout(),Q=await this.tree.host.navigateFrame(this.frameId,_,$?.waitUntil,Z);if(Q&&typeof Q.url==="string"&&Q.url)this.snapshot.url=Q.url;else this.snapshot.url=_;return this.tree.refresh().catch(()=>{}),null}async waitForLoadState(_="load",$){if(this.assertAttached("waitForLoadState"),this.isMain&&!this.frameId){await this.page().waitForLoadState(_,$);return}let Z=$?.timeout??this.tree.host.defaultTimeout();await this.tree.host.waitForFrameLoadState(this.frameId,_,Z)}scope(){if(this.isMain||!this.parent)return this.page();let _=this.parent.scope();if(this.snapshot.name){let Z=this.snapshot.name.replace(/\\/g,"\\\\").replace(/"/g,"\\\"");return _.frameLocator(`iframe[name="${Z}"], frame[name="${Z}"], iframe[id="${Z}"], frame[id="${Z}"]`).first()}let $=Math.max(0,this.parent.childList.indexOf(this));return _.frameLocator(J6).nth($)}locator(_,$){return this.scope().locator(_,$)}frameLocator(_){return this.scope().frameLocator(_)}getByRole(_,$){return this.scope().getByRole(_,$)}getByText(_,$){return this.scope().getByText(_,$)}getByLabel(_,$){return this.scope().getByLabel(_,$)}getByPlaceholder(_,$){return this.scope().getByPlaceholder(_,$)}getByAltText(_,$){return this.scope().getByAltText(_,$)}getByTitle(_,$){return this.scope().getByTitle(_,$)}getByTestId(_){return this.scope().getByTestId(_)}}class R_{main;byId=new Map;pending=null;host;constructor(_){this.host=_,this.main=new a0(this,"",null,!0,{url:"",name:""})}frames(){this.refresh().catch(()=>{});let _=[],$=new Set,Z=(Q)=>{if($.has(Q))return;$.add(Q),_.push(Q),Q.childList.forEach(Z)};return Z(this.main),_}frame(_){let $=typeof _==="string"?{name:_}:_;for(let Z of this.frames()){if($.name!==void 0&&Z.name()!==$.name)continue;if($.url!==void 0&&!this.host.matchesUrl(Z.url(),$.url))continue;return Z}return null}refresh(){return this.pending??=(async()=>{try{let _=await this.host.listFrames();if(Array.isArray(_)&&_.length>0)this.applySnapshot(_)}finally{this.pending=null}})(),this.pending}applyEvent(_){let $=_.frame_id;if(!$)return null;if(_.type==="frame_attached"){let Z=this.byId.get($);if(Z)return Z.update({name:_.name,url:_.url}),null;let Q=_.parent_frame_id&&this.byId.has(_.parent_frame_id)?this.byId.get(_.parent_frame_id):this.main,G=new a0(this,$,Q,!1,{url:_.url??"",name:_.name??""});if(this.byId.set($,G),!Q.childList.includes(G))Q.childList.push(G);return{event:"frameattached",frame:G}}if(_.type==="frame_navigated"){if(!_.parent_frame_id&&(this.main.frameId===""||this.main.frameId===$))return this.main.frameId=$,this.byId.set($,this.main),this.main.update({url:_.url??"",name:_.name??""}),{event:"framenavigated",frame:this.main};let Q=this.byId.get($);if(!Q){let G=_.parent_frame_id&&this.byId.has(_.parent_frame_id)?this.byId.get(_.parent_frame_id):this.main;if(Q=new a0(this,$,G,!1,{url:_.url??"",name:_.name??""}),this.byId.set($,Q),!G.childList.includes(Q))G.childList.push(Q)}else Q.update({url:_.url,name:_.name});return{event:"framenavigated",frame:Q}}if(_.type==="frame_detached"){let Z=this.byId.get($);if(!Z||Z===this.main)return null;let Q=(G)=>{G.detached=!0,this.byId.delete(G.frameId);let Y=G.childList;G.childList=[];for(let J of Y)Q(J)};if(Q(Z),Z.parent)Z.parent.childList=Z.parent.childList.filter((G)=>G!==Z);return{event:"framedetached",frame:Z}}return null}applySnapshot(_){let $=new Set,Z=_.find((Q)=>Q.is_main)??_[0];if(Z){if(this.main.frameId&&this.main.frameId!==Z.frame_id)this.byId.delete(this.main.frameId);this.main.frameId=Z.frame_id,this.main.update({url:Z.url,name:Z.name}),this.byId.set(Z.frame_id,this.main),$.add(Z.frame_id)}for(let Q of _){if(Q.frame_id===this.main.frameId)continue;$.add(Q.frame_id);let G=this.byId.get(Q.frame_id);if(!G)G=new a0(this,Q.frame_id,this.main,!1,{url:Q.url,name:Q.name}),this.byId.set(Q.frame_id,G);else G.detached=!1,G.update({url:Q.url,name:Q.name})}for(let[Q,G]of[...this.byId.entries()]){if(G===this.main)continue;if(!$.has(Q))G.detached=!0,this.byId.delete(Q)}for(let Q of this.byId.values())Q.childList=[];for(let Q of _){if(Q.frame_id===this.main.frameId)continue;let G=this.byId.get(Q.frame_id);if(!G)continue;let Y=Q.parent_frame_id&&this.byId.has(Q.parent_frame_id)?this.byId.get(Q.parent_frame_id):this.main;G.parent=Y,Y.childList.push(G)}}}x1(a0.prototype);J1(a0.prototype,"frame");import O_ from"node:crypto";import q$ from"node:net";import K6 from"node:tls";var u1="__pr_ws_route_bridge",j$=/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/,F$=65536,I_=67108864,C$=123,U$=4096;function P$(_){return typeof _==="number"&&(_===1000||_>=3000&&_<=4999)}function w$(_,$){let Z=Buffer.from(_,"utf8");if(Z.length<=$)return Z;let Q=$;while(Q>0&&(Z[Q]&192)===128)Q--;return Z.subarray(0,Q)}function W6(_,$,Z){let Q=globalThis.WebSocket,G=$.length>0?new Q(_,$):new Q(_);G.binaryType="arraybuffer";let Y=!1,J=!1,X=null,K=[],N=(V,W)=>{if(J)return;try{if(P$(V)){let L=w$(W??"",C$).toString("utf8");G.close(V,L)}else G.close()}catch{try{G.close()}catch{}}};return G.addEventListener("open",()=>{Y=!0,Z.onOpen(G.protocol||"",G.extensions||"");while(K.length>0&&G.readyState===Q.OPEN){let V=K.shift();try{G.send(V)}catch{break}}if(X){let V=X;X=null,N(V.code,V.reason)}}),G.addEventListener("message",(V)=>{let W=V.data;if(typeof W==="string")Z.onMessage(W);else if(W instanceof ArrayBuffer)Z.onMessage(Buffer.from(W));else if(ArrayBuffer.isView(W))Z.onMessage(Buffer.from(W.buffer,W.byteOffset,W.byteLength));else if(typeof Blob<"u"&&W instanceof Blob)W.arrayBuffer().then((L)=>Z.onMessage(Buffer.from(L))).catch(()=>{});else Z.onMessage(String(W))}),G.addEventListener("error",()=>{if(!J)Z.onError()}),G.addEventListener("close",(V)=>{if(J)return;J=!0,Z.onClose(V.code??1005,V.reason??"",!!V.wasClean)}),{send(V){if(J)return;if(!Y){K.push(V);return}if(G.readyState===Q.OPEN)try{G.send(V)}catch{}},close(V,W){if(J)return;if(!Y){X={code:V,reason:W},N(V,W);return}N(V,W)},terminate(){if(J)return;J=!0;try{G.close()}catch{}}}}function N6(_,$,Z,Q=!1){let G=$.filter((S)=>j$.test(S)),Y=new URL(_),J=Y.protocol==="wss:",X=Y.port?Number(Y.port):J?443:80,K=Y.hostname,N=`${Y.pathname||"/"}${Y.search||""}`,V=O_.randomBytes(16).toString("base64"),W=O_.createHash("sha1").update(V+"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64"),L=J?K6.connect({host:K,port:X,rejectUnauthorized:!Q,...q$.isIP(K)===0?{servername:K}:{}}):q$.connect({host:K,port:X}),T=!1,B=!1,z=Buffer.alloc(0),M=null,H=[],R=0,C=[],f=null,c=(S,k,h)=>{if(B)return;B=!0;try{L.destroy()}catch{}Z.onClose(S,k,h)},l=(S,k)=>{if(B||L.destroyed)return;let h=k.length,g=O_.randomBytes(4),a=6;if(h>=126&&h<65536)a+=2;else if(h>=65536)a+=8;let O=Buffer.allocUnsafe(a+h);O[0]=128|S&15;let E=2;if(h<126)O[1]=128|h;else if(h<65536)O[1]=254,O.writeUInt16BE(h,2),E=4;else O[1]=255,O.writeBigUInt64BE(BigInt(h),2),E=10;g.copy(O,E),E+=4;for(let x=0;x<h;x++)O[E+x]=k[x]^g[x&3];try{L.write(O)}catch{}},A0=(S)=>{if(typeof S==="string")l(1,Buffer.from(S,"utf8"));else l(2,Buffer.from(S))},W0=(S,k)=>{if(P$(S)){let h=w$(k??"",C$),g=Buffer.allocUnsafe(2+h.length);g.writeUInt16BE(S,0),h.copy(g,2),l(8,g)}else l(8,Buffer.alloc(0))},t=()=>{while(!B){if(z.length<2)return;let S=z[0],k=z[1],h=(S&128)!==0,g=S&15,a=(k&128)!==0,O=k&127,E=2;if(O===126){if(z.length<4)return;O=z.readUInt16BE(2),E=4}else if(O===127){if(z.length<10)return;let A=z.readBigUInt64BE(2);if(A>BigInt(I_)){Z.onError(),c(1009,"Message too big",!1);return}O=Number(A),E=10}if(O>I_){Z.onError(),c(1009,"Message too big",!1);return}let x=a?4:0;if(z.length<E+x+O)return;let F=Buffer.from(z.subarray(E+x,E+x+O));if(a){let A=z.subarray(E,E+4);for(let D=0;D<F.length;D++)F[D]^=A[D&3]}if(z=z.subarray(E+x+O),g===8){let A=1005,D="";if(F.length>=2)A=F.readUInt16BE(0),D=F.subarray(2).toString("utf8");W0(A,D),c(A,D,!0);return}if(g===9){l(10,F);continue}if(g===10)continue;if(g===0){if(M===null)continue;if(R+=F.length,R>I_){M=null,H=[],R=0,Z.onError(),c(1009,"Message too big",!1);return}if(H.push(F),h){let A=Buffer.concat(H),D=M;M=null,H=[],R=0,Z.onMessage(D===1?A.toString("utf8"):A)}continue}if(g===1||g===2)if(h)Z.onMessage(g===1?F.toString("utf8"):F);else M=g,H=[F],R=F.length}};return L.on("connect",()=>{let S=[`GET ${N} HTTP/1.1`,`Host: ${Y.host}`,"Upgrade: websocket","Connection: Upgrade",`Sec-WebSocket-Key: ${V}`,"Sec-WebSocket-Version: 13"];if(G.length>0)S.push(`Sec-WebSocket-Protocol: ${G.join(", ")}`);S.push("",""),L.write(S.join(`\r
`))}),L.on("data",(S)=>{if(z=z.length===0?S:Buffer.concat([z,S]),!T){let k=z.indexOf(`\r
\r
`);if(k===-1){if(z.length>F$)Z.onError(),c(1006,"WebSocket handshake too large",!1);return}if(k>F$){Z.onError(),c(1006,"WebSocket handshake too large",!1);return}let h=z.subarray(0,k).toString("utf8");z=z.subarray(k+4);let g=h.split(`\r
`);if(!(g[0]??"").includes(" 101 ")){Z.onError(),c(1006,"WebSocket handshake failed",!1);return}let O=new Map;for(let A=1;A<g.length;A++){let D=g[A].indexOf(":");if(D>0)O.set(g[A].slice(0,D).trim().toLowerCase(),g[A].slice(D+1).trim())}let E=(O.get("upgrade")??"").toLowerCase(),x=(O.get("connection")??"").toLowerCase().split(",").map((A)=>A.trim());if(E!=="websocket"||!x.includes("upgrade")){Z.onError(),c(1006,"Invalid WebSocket upgrade headers",!1);return}if(O.get("sec-websocket-accept")!==W){Z.onError(),c(1006,"Invalid Sec-WebSocket-Accept",!1);return}let F=O.get("sec-websocket-protocol");if(F!==void 0&&!G.includes(F)){Z.onError(),c(1006,"Unexpected Sec-WebSocket-Protocol",!1);return}T=!0,Z.onOpen(F??"",O.get("sec-websocket-extensions")??"");while(C.length>0&&!B)A0(C.shift());if(f){let A=f;f=null,W0(A.code,A.reason),L.end()}}t()}),L.on("error",()=>{if(!B)Z.onError()}),L.on("close",()=>{c(1006,"",!1)}),{send(S){if(B)return;if(!T){C.push(S);return}A0(S)},close(S,k){if(B)return;if(!T){f={code:S,reason:k};return}W0(S,k),L.end()},terminate(){if(B)return;B=!0;try{L.destroy()}catch{}}}}function V6(_,$,Z,Q=!1){let G=typeof globalThis.Bun<"u",Y=Q&&_.toLowerCase().startsWith("wss:");if(!G&&!Y&&typeof globalThis.WebSocket==="function")return W6(_,$,Z);return N6(_,$,Z,Q)}class E${id;url;protocols;pageRoute;ignoreHTTPSErrors;pageQueue=[];preOpenPageQueue=[];pullWaiter=null;pageOpened=!1;pageClosed=!1;pageSentClose=!1;pageMessageHandler=null;pageCloseHandler=null;serverConnected=!1;serverClosed=!1;upstream=null;serverMessageHandler=null;serverCloseHandler=null;disposed=!1;constructor(_,$,Z,Q=!1){this.id=_,this.url=$,this.protocols=Z,this.ignoreHTTPSErrors=Q,this.pageRoute={url:()=>this.url,send:(G)=>{this.sendToPage(G)},close:async(G)=>{this.closePage(G)},onMessage:(G)=>{this.pageMessageHandler=G},onClose:(G)=>{this.pageCloseHandler=G},connectToServer:()=>this.connectToServer()}}onHandlerSettled(){if(this.disposed||this.serverConnected||this.pageOpened||this.pageClosed)return;this.emitPageOpen("","")}pullEvents(){if(this.pageQueue.length>0){let _=this.pageQueue;return this.pageQueue=[],Promise.resolve(_)}if(this.disposed||this.pageClosed)return Promise.resolve([]);if(this.pullWaiter)clearTimeout(this.pullWaiter.timer),this.pullWaiter.resolve([]),this.pullWaiter=null;return new Promise((_)=>{let $=setTimeout(()=>{if(this.pullWaiter?.resolve===_)this.pullWaiter=null,_([])},15000);$.unref?.(),this.pullWaiter={resolve:_,timer:$}})}handlePageMessage(_,$){if(this.disposed)return;let Z=_==="binary"?Buffer.from($,"base64"):$;if(this.pageMessageHandler)Promise.resolve(this.pageMessageHandler(Z)).catch(()=>{});else if(this.upstream&&!this.serverClosed)this.upstream.send(Z)}handlePageClose(_,$){if(this.disposed||this.pageSentClose)return;if(this.pageSentClose=!0,this.pageCloseHandler){Promise.resolve(this.pageCloseHandler(_,$)).catch(()=>{}).finally(()=>{if(!this.pageClosed)this.closePage({code:_??1000,reason:$??""})});return}if(this.upstream&&!this.serverClosed)this.closeServer({code:_,reason:$});else if(!this.pageClosed)this.closePage({code:_??1000,reason:$??""})}dispose(){if(this.disposed)return;if(this.disposed=!0,this.upstream)this.upstream.terminate(),this.upstream=null;if(this.serverClosed=!0,this.pullWaiter)clearTimeout(this.pullWaiter.timer),this.pullWaiter.resolve([]),this.pullWaiter=null;this.pageQueue=[],this.preOpenPageQueue=[]}pushToPage(_){if(this.disposed)return;if(this.pullWaiter){let{resolve:$,timer:Z}=this.pullWaiter;if(clearTimeout(Z),this.pullWaiter=null,this.pageQueue.length>0){let Q=[...this.pageQueue,_];this.pageQueue=[],$(Q)}else $([_]);return}if(this.pageQueue.length>=U$){if(_.type==="close"){let $=this.pageQueue[0]?.type==="open"?this.pageQueue[0]:null;this.pageQueue=$?[$,_]:[_]}else if(_.type==="message"){let $=this.pageQueue[0]?.type==="open"?1:0;if($<this.pageQueue.length)this.pageQueue.splice($,1);this.pageQueue.push(_)}return}this.pageQueue.push(_)}emitPageOpen(_,$){if(this.pageOpened||this.pageClosed||this.disposed)return;if(this.pageOpened=!0,this.pushToPage({type:"open",protocol:_,extensions:$}),this.preOpenPageQueue.length>0){let Z=this.preOpenPageQueue;this.preOpenPageQueue=[];for(let Q of Z)this.pushToPage(Q)}}sendToPage(_){if(this.pageClosed||this.disposed)return;let $=typeof _==="string"?{type:"message",kind:"text",data:_}:{type:"message",kind:"binary",data:Buffer.from(_).toString("base64")};if(!this.pageOpened){if(this.serverConnected){if(this.preOpenPageQueue.length>=U$)this.preOpenPageQueue.shift();this.preOpenPageQueue.push($);return}this.emitPageOpen("","")}this.pushToPage($)}closePage(_){if(this.pageClosed||this.disposed)return;this.pageClosed=!0;let $=_?.code??1000,Z=_?.reason??"",Q=$===1000||$>=3000&&$<=4999;this.pushToPage({type:"close",code:$,reason:Z,wasClean:Q})}closeServer(_){if(this.serverClosed||!this.upstream)return;this.serverClosed=!0,this.upstream.close(_?.code,_?.reason)}connectToServer(){if(this.serverConnected)throw Error("WebSocketRoute.connectToServer: already connected to server");return this.serverConnected=!0,this.upstream=V6(this.url,this.protocols,{onOpen:($,Z)=>{if(this.disposed)return;this.emitPageOpen($,Z)},onMessage:($)=>{if(this.disposed)return;if(this.serverMessageHandler)Promise.resolve(this.serverMessageHandler($)).catch(()=>{});else this.sendToPage($)},onError:()=>{if(this.disposed||this.pageClosed)return;this.pushToPage({type:"error"})},onClose:($,Z,Q)=>{if(this.serverClosed=!0,this.disposed)return;if(this.serverCloseHandler)Promise.resolve(this.serverCloseHandler($,Z)).catch(()=>{});else if(!this.pageClosed)this.pageClosed=!0,this.pushToPage({type:"close",code:$,reason:Z,wasClean:Q})}},this.ignoreHTTPSErrors),{url:()=>this.url,send:($)=>{if(this.disposed||this.serverClosed||!this.upstream)return;this.upstream.send(typeof $==="string"?$:Buffer.from($))},close:async($)=>{this.closeServer($)},onMessage:($)=>{this.serverMessageHandler=$},onClose:($)=>{this.serverCloseHandler=$},connectToServer:()=>{throw Error("WebSocketRoute.connectToServer: cannot be called on a server-side WebSocketRoute")}}}}class q_{pageRoutes=[];getContextRoutes;matchesUrl;ignoreHTTPSErrors;connections=new Map;disposed=!1;constructor(_,$,Z=!1){this.getContextRoutes=_,this.matchesUrl=$,this.ignoreHTTPSErrors=Z}addPageRoute(_){this.pageRoutes.push(_)}findMatch(_){for(let Z=this.pageRoutes.length-1;Z>=0;Z--)if(this.matchesUrl(_,this.pageRoutes[Z].matcher))return this.pageRoutes[Z];let $=this.getContextRoutes();for(let Z=$.length-1;Z>=0;Z--)if(this.matchesUrl(_,$[Z].matcher))return $[Z];return null}async handleBridgeCall(_,$){if(this.disposed){if(_==="open")return{matched:!1};if(_==="pull")return[];return null}let Z=typeof $?.id==="string"?$.id:"";if(_==="open"){if(!Z)return{matched:!1};let G=typeof $?.url==="string"?$.url:"",Y=Array.isArray($?.protocols)?$.protocols.map((V)=>String(V)):[];for(let V of Y)if(!j$.test(V))return{matched:!1};let J=this.findMatch(G);if(!J)return{matched:!1};let X=this.connections.get(Z);if(X)X.dispose(),this.connections.delete(Z);let K=new E$(Z,G,Y,this.ignoreHTTPSErrors);this.connections.set(Z,K);let N;try{N=Promise.resolve(J.handler(K.pageRoute))}catch(V){N=Promise.reject(V)}return N.then(()=>{K.onHandlerSettled()}).catch(()=>{K.onHandlerSettled()}),{matched:!0}}let Q=this.connections.get(Z);if(!Q)return _==="pull"?[]:null;if(_==="pull"){let G=await Q.pullEvents();if(G.some((Y)=>Y.type==="close"))this.connections.delete(Z);return G}if(_==="send"){let G=$?.kind==="binary"?"binary":"text",Y=typeof $?.data==="string"?$.data:"";return Q.handlePageMessage(G,Y),null}if(_==="close"){let G=typeof $?.code==="number"?$.code:void 0,Y=typeof $?.reason==="string"?$.reason:void 0;if(Q.handlePageClose(G,Y),$?.unload===!0)Q.dispose(),this.connections.delete(Z);return null}return null}dispose(){if(this.disposed)return;this.disposed=!0;for(let _ of this.connections.values())_.dispose();this.connections.clear()}}var c1=`(() => {
  if (globalThis.__prWsRouteInstalled) return;
  globalThis.__prWsRouteInstalled = true;

  const NativeWebSocket = globalThis.WebSocket;
  if (typeof NativeWebSocket !== 'function') return;

  const BINDING = ${JSON.stringify(u1)};
  const PROTOCOL_TOKEN_RE = /^[!#$%&'*+\\-.^_\`|~0-9A-Za-z]+$/;
  const priv = new WeakMap();
  const activeRoutedIds = new Set();
  let nextId = 1;

  function bytesToBase64(bytes) {
    let bin = '';
    for (let i = 0; i < bytes.length; i += 8192) {
      const slice = bytes.subarray(i, i + 8192);
      bin += String.fromCharCode.apply(null, slice);
    }
    return btoa(bin);
  }

  function base64ToBytes(b64) {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  function resolveWsUrl(rawUrl) {
    const base = typeof globalThis.location !== 'undefined' && globalThis.location && globalThis.location.href
      ? globalThis.location.href
      : undefined;
    const parsed = base ? new URL(String(rawUrl), base) : new URL(String(rawUrl));
    if (parsed.protocol === 'http:') parsed.protocol = 'ws:';
    else if (parsed.protocol === 'https:') parsed.protocol = 'wss:';
    if (parsed.protocol !== 'ws:' && parsed.protocol !== 'wss:') {
      throw new DOMException("The URL's scheme must be either 'ws' or 'wss'.", 'SyntaxError');
    }
    return { href: parsed.href, origin: parsed.origin };
  }

  function normalizeProtocols(protocols) {
    if (protocols === undefined) return [];
    const list = typeof protocols === 'string' ? [protocols] : Array.from(protocols, String);
    const seen = new Set();
    for (const p of list) {
      if (!PROTOCOL_TOKEN_RE.test(p)) {
        throw new DOMException("The subprotocol '" + p + "' is invalid.", 'SyntaxError');
      }
      if (seen.has(p)) {
        throw new DOMException("The subprotocol '" + p + "' is duplicated.", 'SyntaxError');
      }
      seen.add(p);
    }
    return list;
  }

  function bridgeCall(action, payload) {
    const fn = globalThis[BINDING];
    if (typeof fn !== 'function') {
      return Promise.resolve(action === 'open' ? { matched: false } : action === 'pull' ? [] : null);
    }
    return Promise.resolve(fn(action, payload));
  }

  function cleanupActiveOnUnload() {
    if (activeRoutedIds.size === 0) return;
    const ids = Array.from(activeRoutedIds);
    activeRoutedIds.clear();
    for (const id of ids) {
      void bridgeCall('close', { id, code: 1001, reason: 'Page navigating', unload: true }).catch(() => {});
    }
  }

  if (typeof globalThis.addEventListener === 'function') {
    globalThis.addEventListener('pagehide', cleanupActiveOnUnload);
    globalThis.addEventListener('beforeunload', cleanupActiveOnUnload);
  }

  class RoutedWebSocket extends EventTarget {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;

    constructor(url, protocols) {
      super();
      const resolved = resolveWsUrl(url);
      const protocolList = normalizeProtocols(protocols);

      const st = {
        id: 'ws_' + (nextId++) + '_' + Math.random().toString(36).slice(2, 8),
        rawUrl: url,
        rawProtocols: protocols,
        url: resolved.href,
        origin: resolved.origin,
        readyState: RoutedWebSocket.CONNECTING,
        protocol: '',
        extensions: '',
        binaryType: 'blob',
        bufferedAmount: 0,
        native: null,
        mode: 'pending', // 'pending' | 'intercepted' | 'passthrough'
        pendingClose: null,
        sendChain: Promise.resolve(),
        handlers: { open: null, message: null, error: null, close: null },
        wrappers: { open: null, message: null, error: null, close: null },
      };
      priv.set(this, st);

      void bridgeCall('open', {
        id: st.id,
        url: st.url,
        protocols: protocolList,
      }).then((res) => {
        if (res && res.matched) {
          st.mode = 'intercepted';
          activeRoutedIds.add(st.id);
          if (st.pendingClose) {
            const pc = st.pendingClose;
            st.pendingClose = null;
            sendCloseToNode(st, pc.code, pc.reason);
          }
          void runPullLoop(this, st);
        } else {
          switchToPassthrough(this, st);
        }
      }, () => {
        switchToPassthrough(this, st);
      });
    }

    get url() { const st = priv.get(this); return st.native ? st.native.url : st.url; }
    get readyState() { const st = priv.get(this); return st.native ? st.native.readyState : st.readyState; }
    get protocol() { const st = priv.get(this); return st.native ? st.native.protocol : st.protocol; }
    get extensions() { const st = priv.get(this); return st.native ? st.native.extensions : st.extensions; }
    get bufferedAmount() { const st = priv.get(this); return st.native ? st.native.bufferedAmount : st.bufferedAmount; }

    get binaryType() { const st = priv.get(this); return st.native ? st.native.binaryType : st.binaryType; }
    set binaryType(val) {
      if (val !== 'blob' && val !== 'arraybuffer') return;
      const st = priv.get(this);
      st.binaryType = val;
      if (st.native) st.native.binaryType = val;
    }

    get onopen() { return priv.get(this).handlers.open; }
    set onopen(fn) { setEventHandler(this, priv.get(this), 'open', fn); }
    get onmessage() { return priv.get(this).handlers.message; }
    set onmessage(fn) { setEventHandler(this, priv.get(this), 'message', fn); }
    get onerror() { return priv.get(this).handlers.error; }
    set onerror(fn) { setEventHandler(this, priv.get(this), 'error', fn); }
    get onclose() { return priv.get(this).handlers.close; }
    set onclose(fn) { setEventHandler(this, priv.get(this), 'close', fn); }

    send(data) {
      const st = priv.get(this);
      if (st.native) {
        return st.native.send(data);
      }
      if (st.readyState === RoutedWebSocket.CONNECTING) {
        throw new DOMException(
          "Failed to execute 'send' on 'WebSocket': Still in CONNECTING state.",
          'InvalidStateError'
        );
      }
      if (st.readyState === RoutedWebSocket.CLOSING || st.readyState === RoutedWebSocket.CLOSED) {
        return;
      }

      if (typeof data === 'string') {
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'text', data })
        ).catch(() => {});
      } else if (data instanceof ArrayBuffer) {
        const b64 = bytesToBase64(new Uint8Array(data));
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'binary', data: b64 })
        ).catch(() => {});
      } else if (ArrayBuffer.isView(data)) {
        const b64 = bytesToBase64(new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'binary', data: b64 })
        ).catch(() => {});
      } else if (typeof Blob !== 'undefined' && data instanceof Blob) {
        st.sendChain = st.sendChain.then(async () => {
          const buf = await data.arrayBuffer();
          const b64 = bytesToBase64(new Uint8Array(buf));
          await bridgeCall('send', { id: st.id, kind: 'binary', data: b64 });
        }).catch(() => {});
      } else {
        const str = String(data);
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'text', data: str })
        ).catch(() => {});
      }
    }

    close(code, reason) {
      const st = priv.get(this);
      if (st.native) {
        if (code !== undefined) return st.native.close(code, reason);
        return st.native.close();
      }
      if (code !== undefined) {
        if (typeof code !== 'number' || (code !== 1000 && (code < 3000 || code > 4999))) {
          throw new DOMException(
            "Failed to execute 'close' on 'WebSocket': The code must be either 1000, or between 3000 and 4999.",
            'InvalidAccessError'
          );
        }
      }
      if (st.readyState === RoutedWebSocket.CLOSING || st.readyState === RoutedWebSocket.CLOSED) {
        return;
      }
      st.readyState = RoutedWebSocket.CLOSING;
      if (st.mode === 'pending') {
        st.pendingClose = { code, reason };
      } else {
        sendCloseToNode(st, code, reason);
      }
    }
  }

  function setEventHandler(self, st, type, fn) {
    if (st.wrappers[type]) {
      self.removeEventListener(type, st.wrappers[type]);
      st.wrappers[type] = null;
    }
    if (typeof fn === 'function') {
      st.handlers[type] = fn;
      const wrapper = (ev) => fn.call(self, ev);
      st.wrappers[type] = wrapper;
      self.addEventListener(type, wrapper);
    } else {
      st.handlers[type] = null;
    }
  }

  function sendCloseToNode(st, code, reason) {
    st.sendChain = st.sendChain.then(() =>
      bridgeCall('close', {
        id: st.id,
        code: code !== undefined ? code : 1000,
        reason: reason !== undefined ? String(reason) : '',
      })
    ).catch(() => {});
  }

  function switchToPassthrough(self, st) {
    if (st.mode !== 'pending') return;
    st.mode = 'passthrough';
    let native;
    try {
      native = st.rawProtocols !== undefined
        ? new NativeWebSocket(st.rawUrl, st.rawProtocols)
        : new NativeWebSocket(st.rawUrl);
    } catch {
      st.readyState = RoutedWebSocket.CLOSED;
      self.dispatchEvent(new Event('error'));
      self.dispatchEvent(new CloseEvent('close', { code: 1006, reason: '', wasClean: false }));
      return;
    }
    st.native = native;
    native.binaryType = st.binaryType;

    native.addEventListener('open', () => {
      st.readyState = native.readyState;
      st.protocol = native.protocol;
      st.extensions = native.extensions;
      self.dispatchEvent(new Event('open'));
    });
    native.addEventListener('message', (e) => {
      self.dispatchEvent(new MessageEvent('message', {
        data: e.data,
        origin: e.origin,
        lastEventId: e.lastEventId,
      }));
    });
    native.addEventListener('error', () => {
      st.readyState = native.readyState;
      self.dispatchEvent(new Event('error'));
    });
    native.addEventListener('close', (e) => {
      st.readyState = native.readyState;
      self.dispatchEvent(new CloseEvent('close', {
        code: e.code,
        reason: e.reason,
        wasClean: e.wasClean,
      }));
    });

    if (st.pendingClose) {
      const pc = st.pendingClose;
      st.pendingClose = null;
      if (pc.code !== undefined) native.close(pc.code, pc.reason);
      else native.close();
    }
  }

  async function runPullLoop(self, st) {
    try {
      while (st.readyState !== RoutedWebSocket.CLOSED) {
        let events;
        try {
          events = await bridgeCall('pull', { id: st.id });
        } catch {
          break;
        }
        if (!Array.isArray(events)) break;
        for (const ev of events) {
          if (!ev || typeof ev !== 'object') continue;
          if (ev.type === 'open') {
            if (st.readyState === RoutedWebSocket.CONNECTING) {
              st.readyState = RoutedWebSocket.OPEN;
              st.protocol = ev.protocol || '';
              st.extensions = ev.extensions || '';
              self.dispatchEvent(new Event('open'));
            }
          } else if (ev.type === 'message') {
            if (st.readyState === RoutedWebSocket.CLOSED) continue;
            let data;
            if (ev.kind === 'binary') {
              const bytes = base64ToBytes(ev.data || '');
              data = st.binaryType === 'arraybuffer'
                ? bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength)
                : new Blob([bytes]);
            } else {
              data = ev.data ?? '';
            }
            self.dispatchEvent(new MessageEvent('message', { data, origin: st.origin }));
          } else if (ev.type === 'error') {
            self.dispatchEvent(new Event('error'));
          } else if (ev.type === 'close') {
            if (st.readyState !== RoutedWebSocket.CLOSED) {
              st.readyState = RoutedWebSocket.CLOSED;
              self.dispatchEvent(new CloseEvent('close', {
                code: typeof ev.code === 'number' ? ev.code : 1005,
                reason: typeof ev.reason === 'string' ? ev.reason : '',
                wasClean: ev.wasClean !== false,
              }));
            }
            return;
          }
        }
      }
    } finally {
      activeRoutedIds.delete(st.id);
    }
  }

  Object.defineProperty(RoutedWebSocket.prototype, 'CONNECTING', { value: 0 });
  Object.defineProperty(RoutedWebSocket.prototype, 'OPEN', { value: 1 });
  Object.defineProperty(RoutedWebSocket.prototype, 'CLOSING', { value: 2 });
  Object.defineProperty(RoutedWebSocket.prototype, 'CLOSED', { value: 3 });

  globalThis.WebSocket = RoutedWebSocket;
})();`;function j_(_){let $=()=>{let Q=[];for(let[G,Y]of Object.entries(_()))if(G.toLowerCase()==="set-cookie"&&Y.includes(`
`)){for(let J of Y.split(`
`))if(J.length>0)Q.push({name:G,value:J})}else Q.push({name:G,value:Y});return Q},Z=(Q)=>$().filter((G)=>G.name.toLowerCase()===Q.toLowerCase()).map((G)=>G.value);return{allHeaders:async()=>Object.fromEntries(Object.entries(_()).map(([Q,G])=>[Q.toLowerCase(),G])),headersArray:async()=>$(),headerValue:async(Q)=>{let G=Z(Q);if(!G.length)return null;return G.join(Q.toLowerCase()==="set-cookie"?`
`:", ")},headerValues:async(Q)=>Z(Q)}}function d1(_){if(!_||typeof _!=="object")return{};return Object.fromEntries(Object.entries(_).map(([$,Z])=>[$.toLowerCase(),String(Z)]))}function B1(_){return{url:_.url,method:_.method,headers:_.headers,...j_(_.headers),postData:_.postData,postDataJSON:()=>{let $=_.postData();if($===null)return null;try{return JSON.parse($)}catch{return Object.fromEntries(new URLSearchParams($))}},resourceType:_.resourceType,isNavigationRequest:_.isNavigationRequest??(()=>_.resourceType().toLowerCase()==="document"),response:_.response??(async()=>null),failure:_.failure??(()=>null)}}var L6={aborted:"Aborted",accessdenied:"AccessDenied",addressunreachable:"AddressUnreachable",blockedbyclient:"BlockedByClient",blockedbyresponse:"BlockedByResponse",connectionaborted:"ConnectionAborted",connectionclosed:"ConnectionClosed",connectionfailed:"ConnectionFailed",connectionrefused:"ConnectionRefused",connectionreset:"ConnectionReset",internetdisconnected:"InternetDisconnected",namenotresolved:"NameNotResolved",timedout:"TimedOut",failed:"Failed"};function z6(_){let $=L6[(_??"failed").toLowerCase()];if(!$)throw Error(`Invalid error code: ${_}`);return $}function M1(_,$){if(typeof $==="function")return H6(_,$);return E1(_,$)}function h$(_){if(typeof _!=="string")return"*";let $=_.replace(/\*\*\//g,"*");if(/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test($))return $;if($.startsWith("/"))return`*://*${$}*`;return`*${$}*`}function g$(_,$){if(_ instanceof RegExp&&$ instanceof RegExp)return _.source===$.source&&_.flags===$.flags;return _===$}async function f$(_,$){if(typeof _==="function")return`(${r0(_.toString())})(${$!==void 0?R0($):""});`;if($!==void 0)throw Error("addInitScript only accepts an argument when script is a function");if(typeof _==="string")return _;if(_&&typeof _==="object"){if(typeof _.content==="string")return _.content;if(typeof _.path==="string")return await Z0.readFile(T0.resolve(_.path),"utf8")}throw Error("addInitScript requires a function, string, or { path | content }")}function T6(_){if(!(_ instanceof Error))return!1;let $=_.message;return $.includes("Execution context was destroyed")||$.includes("Cannot find context")||$.includes("Inspected target navigated or closed")||$.includes("navigation committed during JS evaluation")||$.includes("WebContent process terminated")}class D1 extends k${constructor(_,$,Z=!1,Q){super({fallbackPage:_,handleId:null,localValue:$,localUnserializable:Z,preview:Q})}}class v${controlClient;sessionId;dialogId;dialogType;dialogMessage;defaultVal;handled=!1;pendingOp=null;constructor(_,$,Z){this.controlClient=_,this.sessionId=$,this.dialogId=Z.dialog_id,this.dialogType=Z.dialog_type,this.dialogMessage=Z.message,this.defaultVal=Z.default_value??""}type(){return this.dialogType}message(){return this.dialogMessage}defaultValue(){return this.defaultVal}isHandled(){return this.handled}async waitSettled(){if(this.pendingOp)try{await this.pendingOp}catch{}}async accept(_){if(this.handled)return await this.waitSettled();this.handled=!0;let $=this.controlClient.send(this.sessionId,"resolve_dialog",{dialog_id:this.dialogId,accept:!0,prompt_text:_}).then(()=>{return});this.pendingOp=$,await $}async dismiss(){if(this.handled)return await this.waitSettled();this.handled=!0;let _=this.controlClient.send(this.sessionId,"resolve_dialog",{dialog_id:this.dialogId,accept:!1}).then(()=>{return});this.pendingOp=_,await _}}function A6(_){switch(T0.extname(_).toLowerCase()){case".txt":return"text/plain";case".html":case".htm":return"text/html";case".css":return"text/css";case".js":case".mjs":return"application/javascript";case".json":return"application/json";case".png":return"image/png";case".jpg":case".jpeg":return"image/jpeg";case".gif":return"image/gif";case".svg":return"image/svg+xml";case".pdf":return"application/pdf";case".csv":return"text/csv";case".xml":return"application/xml";default:return"application/octet-stream"}}class m${controlClient;sessionId;pageRef;chooserId;multiple;selector;constructor(_,$,Z,Q){this.controlClient=_,this.sessionId=$,this.pageRef=Z,this.chooserId=Q.chooser_id,this.multiple=!!Q.is_multiple,this.selector=Q.selector??null}page(){return this.pageRef}element(){return this.selector?this.pageRef.locator(this.selector):this.pageRef.locator('input[type="file"]').first()}isMultiple(){return this.multiple}async setFiles(_,$){let Z=Array.isArray(_)?_:[_];if(!this.multiple&&Z.length>1)throw Error("Non-multiple file input can only accept single file");let Q=Z.some((Y)=>typeof Y==="string");if(Q&&!Z.every((Y)=>typeof Y==="string"))throw Error("File paths cannot be mixed with buffers");if(!Q&&Z.length>0){let Y=Z.map((J)=>{if(!J||typeof J!=="object"||typeof J.name!=="string"||J.buffer===void 0)throw Error("setFiles expects file paths or { name, mimeType, buffer } objects");return{name:J.name,mime_type:J.mimeType||A6(J.name),base64:Buffer.from(J.buffer).toString("base64")}});await this.controlClient.send(this.sessionId,"resolve_file_chooser",{chooser_id:this.chooserId,files:[],payloads:Y});return}let G=Z.map((Y)=>{if(typeof Y!=="string"||!Y.trim())throw Error("setFiles requires non-empty file path string(s)");return T0.resolve(Y)});await this.controlClient.send(this.sessionId,"resolve_file_chooser",{chooser_id:this.chooserId,files:G,payloads:[]})}}class P_{workerId;workerUrl;client;sessionId;defaultTimeout;onListen;closed=!1;emitter=new Y1;constructor(_,$,Z,Q,G,Y){this.client=_,this.sessionId=$,this.workerId=Z,this.workerUrl=Q,this.defaultTimeout=G,this.onListen=Y}hasCloseListeners(){return!this.closed&&this.emitter.hasListeners("close")}url(){return this.workerUrl}async evaluate(_,$){if(this.closed)throw Error("worker.evaluate: Worker has been closed");let Z=typeof _==="function",Q=typeof _==="function"?`(${r0(_.toString())})(${$!==void 0?R0($):""})`:$!==void 0?`(${_})(${R0($)})`:_,G=Z?`(async () => { const __v = await (${Q}); return __v === undefined ? { __pr_undef: true } : { __pr_val: __v }; })()`:Q,J=(await this.client.send(this.sessionId,"eval_in_worker",{worker_id:this.workerId,expression:G,await_promise:!0})).data?.payload;if(Z&&J&&typeof J==="object"){if("__pr_undef"in J)return;if("__pr_val"in J)return J.__pr_val}return J}async evaluateHandle(_,$){let Z=await this.evaluate(_,$);return new D1(this,Z)}on(_,$){if(this.emitter.addEventListener(_,$,!1),_==="close"&&!this.closed)this.onListen?.();return this}once(_,$){if(this.emitter.addEventListener(_,$,!0),_==="close"&&!this.closed)this.onListen?.();return this}off(_,$){return this.emitter.removeEventListener(_,$),this}async waitForEvent(_,$){if(_==="close"&&this.closed)return this;let Z=typeof $==="function"?$:$?.predicate,G=(typeof $==="function"?void 0:$?.timeout)??this.defaultTimeout();return await P0(new Promise((Y,J)=>{let X=!1,K=(L)=>{if(X)return;if(X=!0,W)clearTimeout(W);this.off(_,V),Y(L)},N=(L)=>{if(X)return;if(X=!0,W)clearTimeout(W);this.off(_,V),J(L)},V=(...L)=>{let T=L.length<=1?L[0]:L;if(!Z){K(T);return}Promise.resolve(Z(T)).then((B)=>{if(B)K(T)}).catch((B)=>N(B))},W=G===0?null:setTimeout(()=>{N(Error(`worker.waitForEvent('${_}') timed out after ${G}ms`))},G);this.on(_,V)}))}markClosed(){if(this.closed)return;this.closed=!0,this.emitter.emitEvent("close",[this])}}class w_{finalizedPath=null;deleted=!1;resolveFinalized;rejectFinalized;finalizedPromise;targetPath;constructor(_){this.targetPath=T0.resolve(_),this.finalizedPromise=new Promise(($,Z)=>{this.resolveFinalized=$,this.rejectFinalized=Z}),this.finalizedPromise.catch(()=>{})}markFinalized(_){if(this.finalizedPath!==null)return;this.finalizedPath=T0.resolve(_),this.resolveFinalized(this.finalizedPath)}markFailed(_){if(this.finalizedPath!==null)return;this.rejectFinalized(_)}isFinalized(){return this.finalizedPath!==null}async path(){return this.finalizedPath??this.targetPath}async saveAs(_){let $=await this.finalizedPromise,Z=T0.resolve(_);await Z0.mkdir(T0.dirname(Z),{recursive:!0}),await Z0.copyFile($,Z)}async delete(){let _=await this.finalizedPromise;if(this.deleted)return;this.deleted=!0;try{await Z0.unlink(_)}catch($){if($?.code!=="ENOENT")throw $}}}function K1(_){let $=_;return typeof $?.width==="number"&&typeof $.height==="number"?{width:$.width,height:$.height}:null}function B6(_){let $=_.replace(/^Uncaught (?:\(in promise\) )?/,""),Z=$.split(`
`),Q=Z.findIndex((X,K)=>K>0&&/^\s+at\s/.test(X)),G=Q>0?Z.slice(0,Q).join(`
`):$,Y=/^((?:[A-Za-z_$][\w$]*)?Error): ?([\s\S]*)$/.exec(G),J=Error(Y?Y[2]:G);if(Y)J.name=Y[1];return J.stack=$,J}var C_=5000,M6=15000;class t0{[S$]=!0;client;sessionId;baseURL;initialActionTimeout;initialNavigationTimeout;defaultTimeoutOverride;defaultNavigationTimeoutOverride;settleMode;socketPath;initOptions;ownsClient;isPrimary;currentUrl="about:blank";pageUrlSeq=0;closed=!1;browserContext;routes=[];harRecorders=[];routeClient=null;routeControlClient=null;routeLoopActive=!1;dialogPollClient=null;dialogControlClient=null;dialogLoopActive=!1;dialogEnablePromise=null;dialogWaiters=[];fileChooserPollClient=null;fileChooserControlClient=null;fileChooserLoopActive=!1;fileChooserEnablePromise=null;fileChooserToggleChain=Promise.resolve();fileChooserWaiters=[];exposedBindings=new Map;bindingPollClient=null;bindingControlClient=null;wsRouteManager=null;wsRouteInstalled=!1;bindingLoopActive=!1;knownWorkers=new Map;workersQueried=!1;workerFeed;openerPage=null;popupClient=null;popupLoopActive=!1;popupWaiters=[];emitter=new Y1;locatorHandlers=[];activeLocatorHandlerEntry=null;lastWaitResponseSeq=0;lastWaitRequestSeq=0;claimedResponseSeqs=new Set;claimedRequestSeqs=new Set;cachedRootLocator=null;viewport=null;videoImpl;videoStopPromise=null;keyboard;mouse;touchscreen;constructor(_,$,Z,Q){if(this.client=_,this.socketPath=$,this.sessionId=Z,this.initOptions={baseURL:Q.baseURL,actionTimeout:Q.actionTimeout,navigationTimeout:Q.navigationTimeout,settleMode:Q.settleMode,slowMo:Q.slowMo},Q.slowMo&&Q.slowMo>0)this.client.setSessionSlowMo(Z,Q.slowMo);this.baseURL=Q.baseURL,this.initialActionTimeout=Q.actionTimeout,this.initialNavigationTimeout=Q.navigationTimeout,this.settleMode=Q.settleMode??"navigation",this.ownsClient=!!Q.ownsClient,this.isPrimary=Q.isPrimary!==!1,this.openerPage=Q.opener??null,this.viewport=K1(Q.viewport),this.videoImpl=Q.videoPath?new w_(Q.videoPath):null,this.workerFeed=new X1({socketPath:$,isClosed:()=>this.closed,onPoll:async(G)=>{let Y=await G.send(this.sessionId,"list_workers");this.reconcileWorkers(Y.data?.payload)},onStateChange:()=>this.syncSessionHook()}),this.consoleFeed=new X1({socketPath:$,isClosed:()=>this.closed,onStart:async(G,Y)=>{if(Y)return;let J=await this.readConsole(G);for(let X of J)this.consoleSeq=Math.max(this.consoleSeq,X.seq)},onPoll:(G)=>this.deliverConsole(G),onStateChange:()=>this.syncSessionHook()}),this.networkFeed=new X1({socketPath:$,isClosed:()=>this.closed,onStart:async(G,Y)=>{if(Y)return;let J=await this.readNetwork(G,this.networkSeq);for(let X of J)this.networkSeq=Math.max(this.networkSeq,X.seq)},onPoll:(G)=>this.deliverNetwork(G),onStateChange:()=>this.syncSessionHook()}),this.frameFeed=new X1({socketPath:$,isClosed:()=>this.closed,onStart:async(G,Y)=>{if(Y)return;let J=await this.readFrameEvents(G,this.frameSeq),X=this.frameTreeOf();for(let V of J)this.frameSeq=Math.max(this.frameSeq,V.seq),X.applyEvent(V.kind);let N=(await G.send(this.sessionId,"list_frames",{},{privileged:!0}).catch(()=>null))?.data?.payload;if(Array.isArray(N)&&N.length>0)X.applySnapshot(N)},onPoll:(G)=>this.deliverFrames(G),onStateChange:()=>this.syncSessionHook()}),H1(Z,{listener:(G,Y)=>{if(Y>this.pageUrlSeq)this.pageUrlSeq=Y,this.currentUrl=G},refresh:()=>this.client.send(this.sessionId,"ping")}),this.keyboard={press:async(G)=>{await this.waitDialogReady();let J=(await this.client.send(this.sessionId,"press",{key:G,snap:!1,strict_settle:!1,timeout_ms:this.defaultTimeout===0?300000:this.defaultTimeout,...this.settleMode==="navigation"?{settle_mode:"navigation"}:{}})).data?.payload;if(J?.url)this.currentUrl=J.url},type:async(G,Y)=>{await this.waitDialogReady();let X=(await this.client.send(this.sessionId,"keyboard_type",{text:G,delay_ms:Y?.delay??0})).data?.payload;if(X?.message&&/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(X.message))this.currentUrl=X.message},down:async(G)=>{await this.waitDialogReady(),await this.client.send(this.sessionId,"keyboard_down",{key:G})},up:async(G)=>{await this.waitDialogReady(),await this.client.send(this.sessionId,"keyboard_up",{key:G})},insertText:async(G)=>{await this.waitDialogReady(),await this.client.send(this.sessionId,"keyboard_insert_text",{text:G})}},this.mouse={move:async(G,Y,J)=>{await this.client.send(this.sessionId,"mouse_move",{x:G,y:Y,steps:J?.steps??1})},down:async(G)=>{await this.waitDialogReady(),await this.client.send(this.sessionId,"mouse_down",{button:G?.button??"left",click_count:G?.clickCount??1})},up:async(G)=>{await this.waitDialogReady(),await this.client.send(this.sessionId,"mouse_up",{button:G?.button??"left",click_count:G?.clickCount??1})},wheel:async(G,Y)=>{await this.waitDialogReady(),await this.client.send(this.sessionId,"mouse_wheel",{delta_x:G,delta_y:Y})},click:async(G,Y,J)=>{await this.waitDialogReady();let K=(await this.client.send(this.sessionId,"mouse_click_at",{x:G,y:Y,click_count:J?.clickCount??1,button:J?.button??"left"})).data?.payload;if(K?.message&&/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(K.message))this.currentUrl=K.message},dblclick:async(G,Y,J)=>{await this.waitDialogReady();let X=J?.button??"left",K=J?.delay??0;if(K>0){await this.mouse.move(G,Y),await this.mouse.down({button:X,clickCount:1}),await D0(K),await this.mouse.up({button:X,clickCount:1}),await this.mouse.down({button:X,clickCount:2}),await D0(K),await this.mouse.up({button:X,clickCount:2});return}let V=(await this.client.send(this.sessionId,"mouse_click_at",{x:G,y:Y,click_count:2,button:X})).data?.payload;if(V?.message&&/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(V.message))this.currentUrl=V.message}},this.touchscreen={tap:async(G,Y)=>{await this.waitDialogReady();let X=(await this.client.send(this.sessionId,"touchscreen_tap",{x:G,y:Y})).data?.payload;if(X?.message&&/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(X.message))this.currentUrl=X.message}}}setBrowserContext(_){this.browserContext=_}setKnownUrl(_){this.currentUrl=_}context(){return this.browserContext}get request(){return this.browserContext.request}get clock(){return this.browserContext.clock}frameTree=null;frameTreeOf(){return this.frameTree??=new R_({page:()=>this,listFrames:async()=>{let $=(await this.client.send(this.sessionId,"list_frames")).data?.payload;return Array.isArray($)?$:[]},evalInFrame:async(_,$,Z,Q)=>{return(await this.client.send(this.sessionId,"eval_in_frame",{frame_id:_,expression:$,await_promise:Z,...Q!==void 0?{timeout_ms:Q}:{}})).data?.payload},navigateFrame:async(_,$,Z,Q)=>{let Y=(await this.client.send(this.sessionId,"navigate_frame",{frame_id:_,url:$,...Z!==void 0?{wait_until:Z}:{},...Q!==void 0?{timeout_ms:Q}:{}})).data?.payload;return{url:typeof Y?.url==="string"?Y.url:$}},waitForFrameLoadState:async(_,$,Z)=>{await this.client.send(this.sessionId,"wait_for_frame_load_state",{frame_id:_,state:$,...Z!==void 0?{timeout_ms:Z}:{}})},matchesUrl:M1,defaultTimeout:()=>this.defaultTimeout,handleHost:()=>this.handleHost()}),this.frameTree}cachedHandleHost=null;handleHost(){return this.cachedHandleHost??={client:this.client,sessionId:this.sessionId,page:()=>this,defaultTimeout:()=>this.defaultTimeout,waitDialogReady:()=>this.waitDialogReady(),syncUrlBestEffort:async()=>{try{let _=await this.client.send(this.sessionId,"locator_query",{query:{query:"page_url"}});if(_.data?.payload)this.currentUrl=String(_.data.payload)}catch{}},resolveFrameById:(_)=>{let $=this.frameTreeOf();if(!_||_==="main"||_===$.main.frameId)return $.main;return $.frames().find((Z)=>Z.frameId===_)??$.main},resolveContentFrame:async(_)=>{let $=this.frameTreeOf();await $.refresh().catch(()=>{});let Z=$.frames().filter((Q)=>Q!==$.main);if(_.name){let Q=Z.find((G)=>G.name()===_.name);if(Q)return Q}if(_.id){let Q=Z.find((G)=>G.name()===_.id);if(Q)return Q}if(_.src){let Q=Z.find((G)=>G.url()===_.src||G.url().endsWith(_.src));if(Q)return Q}return Z.length===1?Z[0]:null}},this.cachedHandleHost}async refreshFramesAfterNavigation(){let _=[this.frameTreeOf().refresh().catch(()=>{})];if(this.hasWorkerListeners()||this.knownWorkers.size>0||this.workersQueried)_.push(this.syncWorkers().catch(()=>{}));if(this.browserContext?.hasServiceWorkerInterest())_.push(this.browserContext.syncServiceWorkers().catch(()=>{}));let $;try{await Promise.race([Promise.all(_),new Promise((Z)=>{$=setTimeout(Z,300)})])}finally{if($!==void 0)clearTimeout($)}}mainFrame(){return this.frameTreeOf().main}frames(){return this.frameTreeOf().frames()}frame(_){return this.frameTreeOf().frame(_)}isClosed(){return this.closed}async waitDialogReady(){if(this.dialogEnablePromise)await this.dialogEnablePromise;if(this.fileChooserEnablePromise)await this.fileChooserEnablePromise}getOrCreateFileChooserControlClient(){if(!this.fileChooserControlClient)this.fileChooserControlClient=new u(this.socketPath);return this.fileChooserControlClient}hasFileChooserConsumers(){return this.emitter.hasListeners("filechooser")||this.fileChooserWaiters.length>0}ensureFileChooserLoop(){let _=this.getOrCreateFileChooserControlClient();if(!this.fileChooserEnablePromise){let $=this.fileChooserToggleChain.then(()=>{if(this.closed||!this.hasFileChooserConsumers())return;return _.send(this.sessionId,"set_file_chooser_interception",{enabled:!0}).then(()=>{return}).catch(()=>{return})});this.fileChooserToggleChain=$,this.fileChooserEnablePromise=$}if(!this.fileChooserLoopActive&&!this.closed){this.fileChooserLoopActive=!0;let $=new u(this.socketPath);this.fileChooserPollClient=$,this.runFileChooserLoop($)}return this.fileChooserEnablePromise}async runFileChooserLoop(_){try{await this.fileChooserEnablePromise}catch{this.fileChooserLoopActive=!1,_.close();return}while(this.fileChooserLoopActive&&!this.closed&&this.fileChooserPollClient===_)try{let $=await _.send(this.sessionId,"poll_file_chooser",{timeout_ms:400});if(!this.fileChooserLoopActive||this.closed||this.fileChooserPollClient!==_)break;let Z=$.data?.payload;if(!Z||!Z.chooser_id){if(!this.hasFileChooserConsumers())break;continue}let Q=new m$(this.getOrCreateFileChooserControlClient(),this.sessionId,this,Z),G=[...this.fileChooserWaiters];for(let Y of G)try{await Promise.resolve(Y(Q))}catch{}if(await this.emitter.emitEventAsync("filechooser",[Q]),!this.hasFileChooserConsumers()){this.stopFileChooserLoop();break}}catch{break}if(this.fileChooserPollClient===_)this.fileChooserLoopActive=!1,this.fileChooserPollClient=null;_.close()}stopFileChooserLoop(){this.fileChooserEnablePromise=null;let _=this.fileChooserControlClient;if(_){let $=this.fileChooserToggleChain.then(()=>{if(this.closed||this.hasFileChooserConsumers())return;return _.send(this.sessionId,"set_file_chooser_interception",{enabled:!1}).then(()=>{return}).catch(()=>{return})});this.fileChooserToggleChain=$}}hasWorkerListeners(){if(this.emitter.hasListeners("worker"))return!0;for(let _ of this.knownWorkers.values())if(_.hasCloseListeners())return!0;return!1}ensureWorkerFeed(){this.workerFeed.ensure(!0)}stopWorkerFeed(){this.workerFeed.stop()}async syncWorkers(){if(this.closed)return;let _=this.workerFeed.client??this.client;try{let $=await _.send(this.sessionId,"list_workers");this.reconcileWorkers($.data?.payload)}catch{}}flushWorkers(){return this.workerFeed.flush()}reconcileWorkers(_){if(!Array.isArray(_))return;let $=new Set,Z=[];for(let Q of _){if(!Q||typeof Q.worker_id!=="string"||!Q.worker_id)continue;if($.add(Q.worker_id),!this.knownWorkers.has(Q.worker_id)){let G=new P_(this.client,this.sessionId,Q.worker_id,typeof Q.url==="string"?Q.url:"",()=>this.defaultTimeout,()=>this.ensureWorkerFeed());this.knownWorkers.set(Q.worker_id,G),Z.push(G)}}for(let[Q,G]of[...this.knownWorkers.entries()])if(!$.has(Q))this.knownWorkers.delete(Q),G.markClosed();for(let Q of Z)this.emit("worker",Q)}async bringToFront(){if(this.closed)throw Error("page.bringToFront: Target page, context or browser has been closed");await this.client.send(this.sessionId,"bring_to_front")}async opener(){if(this.closed||!this.openerPage||this.openerPage.isClosed())return null;try{if(!await this.evaluate("Boolean(window.opener)"))return null}catch{if(this.closed)return null}return this.openerPage.isClosed()?null:this.openerPage}workers(){if(this.workersQueried=!0,!this.closed)this.syncWorkers();return[...this.knownWorkers.values()]}getOrCreateDialogControlClient(){if(!this.dialogControlClient)this.dialogControlClient=new u(this.socketPath);return this.dialogControlClient}getOrCreatePopupClient(){if(!this.popupClient)this.popupClient=new u(this.socketPath);return this.popupClient}hasPopupConsumers(){return this.emitter.hasListeners("popup")||this.popupWaiters.length>0||this.browserContext.hasPageWaiters()}ensurePopupLoop(){if(this.popupLoopActive||this.closed)return;this.popupLoopActive=!0;let _=this.getOrCreatePopupClient();this.runPopupLoop(_)}async runPopupLoop(_){while(this.popupLoopActive&&!this.closed&&this.popupClient===_)try{let $=await _.send(this.sessionId,"wait_for_popup",{timeout_ms:250});if(!this.popupLoopActive||this.closed||this.popupClient!==_)break;let Z=$.data?.payload;if(Z?.session_id){let Q=await this.browserContext.attachChildSession(Z.session_id,K1(Z.viewport),this,Z.video_path??null),G=[...this.popupWaiters];this.popupWaiters=[];for(let Y of G)Y(Q);this.emit("popup",Q)}if(!this.hasPopupConsumers())break}catch{break}if(this.popupLoopActive=!1,this.popupClient===_)this.popupClient=null;_.close()}hasDialogConsumers(){return this.emitter.hasListeners("dialog")||this.dialogWaiters.length>0}ensureDialogLoop(){let _=this.getOrCreateDialogControlClient();if(!this.dialogEnablePromise)this.dialogEnablePromise=_.send(this.sessionId,"set_dialog_interception",{enabled:!0}).then(()=>{return}).catch(()=>{return});if(!this.dialogLoopActive&&!this.closed){this.dialogLoopActive=!0;let $=new u(this.socketPath);this.dialogPollClient=$,this.runDialogLoop($)}return this.dialogEnablePromise}async runDialogLoop(_){try{await this.dialogEnablePromise}catch{this.dialogLoopActive=!1,_.close();return}while(this.dialogLoopActive&&!this.closed&&this.dialogPollClient===_)try{let $=await _.send(this.sessionId,"poll_dialog",{timeout_ms:400});if(!this.dialogLoopActive||this.closed||this.dialogPollClient!==_)break;let Z=$.data?.payload;if(!Z||!Z.dialog_id)continue;let Q=new v$(this.getOrCreateDialogControlClient(),this.sessionId,Z),G=[...this.dialogWaiters];this.dialogWaiters=[];let Y=G.length>0;for(let J of G)J(Q);if(await this.emitter.emitEventAsync("dialog",[Q]),await Q.waitSettled(),!Y&&!Q.isHandled())try{if(Q.type()==="beforeunload")await Q.accept();else await Q.dismiss()}catch{}}catch{break}if(this.dialogPollClient===_)this.dialogLoopActive=!1,this.dialogPollClient=null;_.close()}consoleFeed;consoleSeq=0;networkFeed;networkSeq=0;frameFeed;frameSeq=0;downloadFeed=null;hasDownloadConsumers(){return this.emitter.hasListeners("download")}ensureDownloadFeed(){if(this.downloadFeed||this.closed)return;this.downloadFeed=new N_(this.socketPath,this.sessionId,this,(_)=>{if(this.emit("download",_),!this.hasDownloadConsumers())this.stopDownloadFeed()})}stopDownloadFeed(){this.downloadFeed?.stop(),this.downloadFeed=null}async readConsole(_){return[...(await _.send(this.sessionId,"get_console",{errors_only:!1,clear:!1,limit:1000},{privileged:!0})).data?.payload??[]].sort((Q,G)=>Q.seq-G.seq)}syncSessionHook(){let _=this.consoleFeed.active,$=this.networkFeed.active,Z=this.workerFeed.active,Q=this.frameFeed.active;if(!_&&!$&&!Z&&!Q){this.client.setSessionHook(this.sessionId,null);return}this.client.setSessionHook(this.sessionId,{before:async()=>{if(this.consoleFeed.active)await this.consoleFeed.waitReady();if(this.networkFeed.active)await this.networkFeed.waitReady();if(this.frameFeed.active)await this.frameFeed.waitReady()},after:async()=>{if(this.consoleFeed.active)await this.consoleFeed.flush();if(this.networkFeed.active)await this.networkFeed.flush();if(this.workerFeed.active)await this.workerFeed.flush();if(this.frameFeed.active)await this.frameFeed.flush()}})}ensureConsoleFeed(_=!1){this.consoleFeed.ensure(_)}flushConsole(){return this.consoleFeed.flush()}async deliverConsole(_){{let $=await this.readConsole(_);for(let Z of $){if(Z.seq<=this.consoleSeq)continue;this.consoleSeq=Z.seq;let Q=Z.kind.message??"",G=Z.kind.type==="console_error"?"error":Z.kind.type==="console_warn"?"warning":Z.kind.type==="console_info"?Z.kind.level||"log":null;if(G){let J=(Array.isArray(Z.kind.args)?Z.kind.args:[]).map((V)=>new D1(this,V.value,Boolean(V.unserializable),V.preview)),X=Z.kind.location,K={url:typeof X?.url==="string"?X.url:"",lineNumber:typeof X?.line_number==="number"?X.line_number:0,columnNumber:typeof X?.column_number==="number"?X.column_number:0},N={type:()=>G,text:()=>Q,args:()=>J,location:()=>({...K}),page:()=>this};this.emit("console",N)}else if(Z.kind.type==="uncaught_error")this.emit("pageerror",B6(Q))}}}hasConsoleListeners(){return this.emitter.hasAnyListeners(["console","pageerror"])}stopConsoleFeed(){this.consoleFeed.stop()}async readNetwork(_,$){return[...(await _.send(this.sessionId,"get_network",{errors_only:!1,clear:!1,limit:1000,since_seq:$,include_started:!0},{privileged:!0})).data?.payload??[]].sort((G,Y)=>G.seq-Y.seq)}ensureNetworkFeed(_=!1){this.networkFeed.ensure(_)}flushNetwork(){return this.networkFeed.flush()}async deliverNetwork(_){let $=await this.readNetwork(_,this.networkSeq);for(let Z of $){if(Z.seq<=this.networkSeq)continue;this.networkSeq=Z.seq;let Q=Z.kind,G=String(Q.url??"");if(!G)continue;if(Q.type==="request_started"){let Y=this.makeStartedRequest(G,Z.seq,Q);this.emit("request",Y)}else if(Q.type==="http_request"||Q.type==="http_failure"){let Y=Number(Q.status??0),J=this.makeNetworkResponse(G,Y,Q),X=J.request();this.emit("response",J),this.emit("requestfinished",X)}else if(Q.type==="request_failed"){let Y=String(Q.method??"GET"),J=d1(Q.request_headers),X=String(Q.error_text??"failed"),K=typeof Q.resource_type==="string"&&Q.resource_type?Q.resource_type:"fetch",N=B1({url:()=>G,method:()=>Y,headers:()=>J,postData:()=>typeof Q.post_data==="string"?Q.post_data:null,resourceType:()=>K,response:async()=>null,failure:()=>({errorText:X})});this.emit("requestfailed",N)}}}hasNetworkListeners(){return this.emitter.hasAnyListeners(["request","response","requestfinished","requestfailed"])}stopNetworkFeed(){this.networkFeed.stop()}async readFrameEvents(_,$){return[...(await _.send(this.sessionId,"get_frame_events",{since_seq:$},{privileged:!0})).data?.payload??[]].sort((G,Y)=>G.seq-Y.seq)}ensureFrameFeed(_=!1){this.frameFeed.ensure(_)}flushFrames(){return this.frameFeed.flush()}async deliverFrames(_){let $=await this.readFrameEvents(_,this.frameSeq),Z=this.frameTreeOf();for(let Q of $){if(Q.seq<=this.frameSeq)continue;this.frameSeq=Q.seq;let G=Z.applyEvent(Q.kind);if(G)this.emit(G.event,G.frame)}}hasFrameListeners(){return this.emitter.hasAnyListeners(["frameattached","framenavigated","framedetached"])}stopFrameFeed(){this.frameFeed.stop()}emit(_,...$){this.emitter.emitEvent(_,$,(Z)=>{if((Z==="console"||Z==="pageerror")&&!this.hasConsoleListeners())this.stopConsoleFeed();if((Z==="request"||Z==="response"||Z==="requestfinished"||Z==="requestfailed")&&!this.hasNetworkListeners())this.stopNetworkFeed();if((Z==="frameattached"||Z==="framenavigated"||Z==="framedetached")&&!this.hasFrameListeners())this.stopFrameFeed()})}async syncTelemetryWatermark(){try{let $=(await this.client.send(this.sessionId,"get_network",{errors_only:!1,clear:!1,limit:200})).data?.payload??[],Z=0;for(let Q of $)if(typeof Q.seq==="number"&&Q.seq>Z)Z=Q.seq;this.lastWaitResponseSeq=Z,this.lastWaitRequestSeq=Z,this.claimedResponseSeqs.clear(),this.claimedRequestSeqs.clear()}catch{}}get defaultTimeout(){return this.resolveActionTimeout()}get navigationTimeout(){return this.resolveNavigationTimeoutRaw()}setDefaultTimeout(_){this.defaultTimeoutOverride=_}setDefaultNavigationTimeout(_){this.defaultNavigationTimeoutOverride=_}hasExplicitActionTimeout(){if(this.defaultTimeoutOverride!==void 0)return!0;if(this.browserContext&&this.browserContext.getDefaultTimeoutOverride()!==void 0)return!0;return this.initialActionTimeout!==void 0}resolveActionTimeout(_,$=C_){if(_!==void 0)return _;if(this.defaultTimeoutOverride!==void 0)return this.defaultTimeoutOverride;if(this.browserContext){let Z=this.browserContext.getDefaultTimeoutOverride();if(Z!==void 0)return Z}else if(this.initialActionTimeout!==void 0)return this.initialActionTimeout;return $}resolveNavigationTimeoutRaw(_){if(_!==void 0)return _;if(this.defaultNavigationTimeoutOverride!==void 0)return this.defaultNavigationTimeoutOverride;if(this.defaultTimeoutOverride!==void 0)return this.defaultTimeoutOverride;if(this.browserContext){let $=this.browserContext.getDefaultNavigationTimeoutOverride();if($!==void 0)return $;let Z=this.browserContext.getDefaultTimeoutOverride();if(Z!==void 0)return Z}else{if(this.initialNavigationTimeout!==void 0)return this.initialNavigationTimeout;if(this.initialActionTimeout!==void 0)return this.initialActionTimeout}return M6}resolveNavTimeout(_){let $=this.resolveNavigationTimeoutRaw(_);return $===0?300000:$}resolveUrl(_){if(!this.baseURL)return _;if(/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(_))return _;return new URL(_,this.baseURL).toString()}navigationWaitUntil(_){let $=_??(this.settleMode==="navigation"?"load":"smart");return $==="load"||$==="domcontentloaded"||$==="commit"?{wait_until:$}:{}}async goto(_,$){await this.waitDialogReady(),await this.syncTelemetryWatermark();let Z=this.resolveUrl(_),G=(await this.client.send(this.sessionId,"open",{url:Z,snap:!1,strict_settle:!1,timeout_ms:this.resolveNavTimeout($?.timeout),...this.navigationWaitUntil($?.waitUntil)})).data?.payload;if(G?.url)this.currentUrl=G.url;else this.currentUrl=Z;return await this.refreshFramesAfterNavigation(),this.makeDocumentResponse(G?.http_status)}async reload(_){let Z=(await this.client.send(this.sessionId,"navigate_history",{direction:"reload",snap:!1,strict_settle:!1,timeout_ms:this.resolveNavTimeout(_?.timeout),...this.navigationWaitUntil(_?.waitUntil)})).data?.payload;if(Z?.url)this.currentUrl=Z.url;return await this.refreshFramesAfterNavigation(),this.makeDocumentResponse(Z?.http_status)}async goBack(_){let Z=(await this.client.send(this.sessionId,"navigate_history",{direction:"back",snap:!1,strict_settle:!1,timeout_ms:this.resolveNavTimeout(_?.timeout),...this.navigationWaitUntil()})).data?.payload;if(Z?.url)this.currentUrl=Z.url;return await this.refreshFramesAfterNavigation(),null}async goForward(_){let Z=(await this.client.send(this.sessionId,"navigate_history",{direction:"forward",snap:!1,strict_settle:!1,timeout_ms:this.resolveNavTimeout(_?.timeout),...this.navigationWaitUntil()})).data?.payload;if(Z?.url)this.currentUrl=Z.url;return await this.refreshFramesAfterNavigation(),null}url(){return this.currentUrl}async title(){let _=await this.client.send(this.sessionId,"locator_query",{query:{query:"page_title"}});return String(_.data?.payload??"")}async content(){let _=await this.client.send(this.sessionId,"locator_query",{query:{query:"page_content"}});return String(_.data?.payload??"")}async setContent(_,$){await this.waitDialogReady(),await this.syncTelemetryWatermark(),await this.client.send(this.sessionId,"set_content",{html:_,timeout_ms:this.resolveNavTimeout($?.timeout),...this.navigationWaitUntil($?.waitUntil)}),await this.refreshFramesAfterNavigation()}async setViewportSize(_){await this.client.send(this.sessionId,"set_viewport",{width:_.width,height:_.height}),this.viewport={width:Math.max(1,_.width),height:Math.max(1,_.height)}}viewportSize(){return K1(this.viewport)}async evaluate(_,$){if($!==void 0&&k1($))return await y1(this.handleHost(),_,$);await this.waitDialogReady();let Z=typeof _==="function"||$!==void 0,Q=typeof _==="function"?`(${r0(_.toString())})(${$!==void 0?R0($):""})`:$!==void 0?`(${_})(${R0($)})`:_,G=Z?`(async () => { const __v = await (${Q}); const __u = typeof location === 'object' && location ? location.href : ''; return __v === undefined ? { __pr_undef: 1, __pr_url: __u } : { __pr_val: __v, __pr_url: __u }; })()`:Q,Y=this.currentUrl,X=(await this.client.send(this.sessionId,"eval",{expression:G})).data?.payload;if(Z&&X&&typeof X==="object"){let K=X;if(typeof K.__pr_url==="string"&&K.__pr_url&&(K.__pr_url!==Y||this.currentUrl===Y))this.currentUrl=K.__pr_url;if("__pr_undef"in K)return;if("__pr_val"in K)return K.__pr_val}return X}async evaluateHandle(_,$){return b1(this.handleHost(),_,$)}async $(_){return h1(this.handleHost(),_)}async $$(_){return g1(this.handleHost(),_)}async $eval(_,$,Z){return f1(this.handleHost(),_,$,Z)}async $$eval(_,$,Z){return v1(this.handleHost(),_,$,Z)}async waitForSelector(_,$){return m1(this.handleHost(),_,$)}async waitForFunction(_,$,Z){let Q=Z?.polling??"raf";if(Q!=="raf"){if(typeof Q!=="number"||!Number.isFinite(Q)||Q<=0)throw Error(typeof Q==="number"?`Cannot poll with non-positive interval: ${Q}`:`Unknown polling option: ${String(Q)}`)}let G=Z?.timeout??this.defaultTimeout,Y=G!==0,J=Math.max(0,G),X=Y?Date.now()+J:1/0,K=Q==="raf"?16:Q,N=typeof _==="function"?`(${r0(_.toString())})(${$!==void 0?R0($):""})`:$!==void 0?`(${_})(${R0($)})`:_,V=(W)=>{return`(async () => {
  const __r = ${W!==void 0?`await new Promise((__res, __rej) => {
    let __settled = false;
    const __t = setTimeout(() => { if (!__settled) { __settled = true; __res({ __pr_timeout: true }); } }, ${W});
    Promise.resolve().then(() => (
${N}
    )).then(
      (__val) => { if (!__settled) { __settled = true; clearTimeout(__t); __res({ __pr_ok: true, __pr_v: __val }); } },
      (__err) => { if (!__settled) { __settled = true; clearTimeout(__t); __rej(__err); } }
    );
  })`:`{ __pr_ok: true, __pr_v: await (
${N}
  ) }`};
  if (__r && __r.__pr_timeout) return { __pr_timeout: true };
  const __v = __r.__pr_v;
  if (!__v) return { __pr_done: false };
  try {
    const __s = JSON.stringify(__v);
    if (__s === undefined) return { __pr_done: true, __pr_unserializable: true };
    return { __pr_done: true, __pr_val: JSON.parse(__s) };
  } catch {
    return { __pr_done: true, __pr_unserializable: true };
  }
})()`};await this.waitDialogReady();while(!0){if(this.closed)throw Error("page.waitForFunction: Target page, context or browser has been closed");let W=Y?X-Date.now():void 0;if(W!==void 0&&W<=0)break;let L=W!==void 0?Math.max(1,Math.ceil(W)):void 0;try{let z=(await this.client.send(this.sessionId,"eval",{expression:V(L),...L!==void 0?{timeout_ms:L}:{}})).data?.payload;if(z&&typeof z==="object"&&z.__pr_timeout)break;if(z&&typeof z==="object"&&z.__pr_done)return new D1(this,z.__pr_val,!!z.__pr_unserializable)}catch(B){if(this.closed)throw Error("page.waitForFunction: Target page, context or browser has been closed");if(W1(B))throw B;if(Y&&B instanceof Error&&B.message.includes("Completion handler for function call is no longer reachable")){let z=X-Date.now();if(z>0)await D0(z);break}if(Y&&(Date.now()>=X||B instanceof Error&&B.message.includes("evaluation did not finish within")))break;if(T6(B)){let z=Y?X-Date.now():25;if(Y&&z<=0)break;await D0(Math.min(25,Math.max(1,z)));continue}throw B}let T=Y?X-Date.now():K;if(Y&&T<=0)break;await D0(Y?Math.min(K,T):K)}throw Error(`page.waitForFunction: Timeout ${J}ms exceeded.`)}async addInitScript(_,$){let Z=await f$(_,$);await this.client.send(this.sessionId,"context_add_init_script",{script:Z,page_only:!0})}hasExposedBinding(_){return this.exposedBindings.has(_)}async exposeFunction(_,$){if(typeof $!=="function")throw Error("page.exposeFunction: callback must be a function");await this.exposeBinding(_,(Z,...Q)=>$(...Q))}async exposeBinding(_,$,Z){if(!_||typeof _!=="string")throw Error("page.exposeBinding: name must be a non-empty string");if(typeof $!=="function")throw Error("page.exposeBinding: callback must be a function");if(this.exposedBindings.has(_))throw Error(`Function "${_}" has been already registered`);if(this.browserContext?.hasExposedBinding(_))throw Error(`Function "${_}" has been already registered in the browser context`);await this.registerExposedBinding(_,$,!!Z?.handle,!1)}async registerExposedBinding(_,$,Z,Q){this.exposedBindings.set(_,{callback:$,needsHandle:Z,fromContext:Q});try{await this.client.send(this.sessionId,"expose_binding",{name:_})}catch(G){throw this.exposedBindings.delete(_),G}this.ensureBindingLoop()}unregisterExposedBindingLocal(_){this.exposedBindings.delete(_)}getOrCreateBindingControlClient(){if(!this.bindingControlClient)this.bindingControlClient=new u(this.socketPath);return this.bindingControlClient}ensureBindingLoop(){if(!this.bindingLoopActive&&!this.closed){this.bindingLoopActive=!0;let _=new u(this.socketPath);this.bindingPollClient=_,this.runBindingLoop(_)}}stopBindingLoop(){this.bindingLoopActive=!1;let _=this.bindingPollClient;this.bindingPollClient=null,_?.close();let $=this.bindingControlClient;this.bindingControlClient=null,$?.close()}async runBindingLoop(_){while(this.bindingLoopActive&&!this.closed&&this.bindingPollClient===_)try{let $=await _.send(this.sessionId,"poll_exposed_binding",{timeout_ms:400});if(!this.bindingLoopActive||this.closed||this.bindingPollClient!==_)break;let Z=$.data?.payload;if(!Z||!Z.call_id)continue;this.handleExposedBindingCall(Z)}catch($){if(!this.bindingLoopActive||this.closed||this.bindingPollClient!==_)break;let Z=$ instanceof Error?$.message:String($);if(/SessionNotFound|closed|aborted|ECONNREFUSED|ENOENT/i.test(Z))break;await new Promise((Q)=>setTimeout(Q,50))}if(this.bindingPollClient===_)this.bindingLoopActive=!1,this.bindingPollClient=null;_.close()}async resolveBindingFrame(_,$,Z){if(_)return this.mainFrame();let Q=(Y)=>{if(Z){let J=Y.find((X)=>X!==this.mainFrame()&&X.name()===Z);if(J)return J}if($){let J=Y.find((X)=>X!==this.mainFrame()&&X.url()===$);if(J)return J}return},G=Q(this.frames());if(G)return G;return await this.frameTreeOf().refresh().catch(()=>{return}),Q(this.frames())??this.mainFrame()}async handleExposedBindingCall(_){let $=this.getOrCreateBindingControlClient(),Z=this.exposedBindings.get(_.name);if(!Z){await $.send(this.sessionId,"resolve_exposed_binding",{call_id:_.call_id,has_result:!1,error:`Function "${_.name}" is not registered`}).catch(()=>{return});return}let G=(Array.isArray(_.args)?_.args:[]).map((X)=>{if(X!==null&&typeof X==="object"&&!Array.isArray(X)&&X.__pr_undef===!0&&Object.keys(X).length===1)return;return X}),Y=await this.resolveBindingFrame(_.is_main_frame!==!1,_.frame_url,_.frame_name),J={context:this.browserContext,page:this,frame:Y};try{let X;if(Z.needsHandle){if(G.length>1)throw Error(`exposeBindingHandle supports a single argument, ${G.length} received`);let K=new D1(this,G[0]);X=await Promise.resolve(Z.callback(J,K))}else X=await Promise.resolve(Z.callback(J,...G));if(X===void 0)await $.send(this.sessionId,"resolve_exposed_binding",{call_id:_.call_id,has_result:!1}).catch(()=>{return});else await $.send(this.sessionId,"resolve_exposed_binding",{call_id:_.call_id,has_result:!0,result:X})}catch(X){let K=X instanceof Error?X.message:String(X),N=X instanceof Error?X.stack:void 0;await $.send(this.sessionId,"resolve_exposed_binding",{call_id:_.call_id,has_result:!1,error:K,...N?{error_stack:N}:{}}).catch(()=>{return})}}async addScriptTag(_){if(!_||typeof _.url!=="string"&&typeof _.path!=="string"&&typeof _.content!=="string")throw Error("page.addScriptTag: Provide an object with a `url`, `path` or `content` property");if(typeof _.url==="string"){let Z=await this.evaluate(async({url:Q,type:G,id:Y})=>{let J=document.createElement("script");if(G)J.type=G;if(Y)J.id=Y;return J.src=Q,await new Promise((X)=>{J.addEventListener("load",()=>X({ok:!0}),{once:!0}),J.addEventListener("error",()=>X({ok:!1,error:`Loading script from ${Q} failed`}),{once:!0}),(document.head||document.documentElement).appendChild(J)})},{url:_.url,type:_.type,id:_.id});if(!Z.ok)throw Error(`page.addScriptTag: ${Z.error}`);return}let $=_.content??"";if(typeof _.path==="string"){let Z=T0.resolve(_.path);$=`${await Z0.readFile(Z,"utf8")}
//# sourceURL=${_.path.replace(/\n/g,"")}`}await this.evaluate(async({content:Z,type:Q,id:G})=>{let Y=document.createElement("script");if(Q)Y.type=Q;if(G)Y.id=G;if(Y.text=Z,(document.head||document.documentElement).appendChild(Y),Q==="module")await new Promise((J)=>setTimeout(J,0))},{content:$,type:_.type,id:_.id})}async addStyleTag(_){if(!_||typeof _.url!=="string"&&typeof _.path!=="string"&&typeof _.content!=="string")throw Error("page.addStyleTag: Provide an object with a `url`, `path` or `content` property");if(typeof _.url==="string"){let Q=await this.evaluate(async({url:G})=>{let Y=document.createElement("link");return Y.rel="stylesheet",Y.href=G,await new Promise((J)=>{Y.addEventListener("load",()=>J({ok:!0}),{once:!0}),Y.addEventListener("error",()=>J({ok:!1,error:`Loading style from ${G} failed`}),{once:!0}),(document.head||document.documentElement).appendChild(Y)})},{url:_.url});if(!Q.ok)throw Error(`page.addStyleTag: ${Q.error}`);return}let $=_.content??"";if(typeof _.path==="string"){let Q=T0.resolve(_.path);$=`${await Z0.readFile(Q,"utf8")}
/*# sourceURL=${_.path.replace(/\n/g,"")} */`}let Z=await this.evaluate(async({content:Q})=>{let G=document.createElement("style");return G.type="text/css",G.appendChild(document.createTextNode(Q)),await new Promise((Y)=>{G.addEventListener("load",()=>Y({ok:!0}),{once:!0}),G.addEventListener("error",()=>Y({ok:!1,error:"Failed to load style tag"}),{once:!0}),(document.head||document.documentElement).appendChild(G)})},{content:$});if(!Z.ok)throw Error(`page.addStyleTag: ${Z.error}`)}isFatalPollError(_){if(W1(_)||this.closed)return!0;let $=_ instanceof Error?_.message:String(_);return $.includes("DaemonSocketClient is closed")||$.includes("SESSION_NOT_FOUND")||$.includes("Target closed")||$.includes("Session closed")}async waitForURL(_,$){let Z=this.resolveNavTimeout($?.timeout),Q=typeof _==="function"?(J)=>{try{return Boolean(_(new URL(J)))}catch{return!1}}:_ instanceof RegExp?(()=>{let J=new RegExp(_.source,_.flags.replace(/g/g,""));return(X)=>J.test(X)})():(()=>{let J=x$(this.resolveUrl(_));return(X)=>J.test(X)})(),G=Date.now(),Y=this.currentUrl;while(!0){if(this.closed)throw Error("waitForURL: page was closed");let J=Math.max(1,Z-(Date.now()-G));try{let K=await this.client.send(this.sessionId,"locator_query",{query:{query:"page_url"},timeout_ms:Math.min(5000,J)}),N=String(K.data?.payload??"");if(this.currentUrl=N,Y=N,Q(N))return}catch(K){if(this.isFatalPollError(K))throw K}let X=Z-(Date.now()-G);if(X<=0)throw Error(`waitForURL timed out after ${Z}ms (last URL: ${Y})`);await D0(Math.min(30,X))}}async waitForNavigation(_){let $=this.resolveNavTimeout(_?.timeout),Z=_?.waitUntil??"load",Q=Date.now(),G=async()=>{if(Z!=="commit"){let J=Math.max(100,$-(Date.now()-Q));await this.waitForLoadState(Z,{timeout:J})}};if(_?.url!==void 0)return await this.waitForURL(_.url,{timeout:$}),await G(),null;let Y=this.currentUrl;if(!Y)try{let J=await this.client.send(this.sessionId,"locator_query",{query:{query:"page_url"},timeout_ms:Math.min(5000,$)});if(J.data?.payload)Y=String(J.data.payload),this.currentUrl=Y}catch(J){if(this.isFatalPollError(J))throw J}while(!0){if(this.closed)throw Error("waitForNavigation: page was closed");let J=Math.max(1,$-(Date.now()-Q));try{let K=await this.client.send(this.sessionId,"locator_query",{query:{query:"page_url"},timeout_ms:Math.min(5000,J)}),N=String(K.data?.payload??"");if(this.currentUrl=N,N&&N!==Y)return await G(),null}catch(K){if(this.isFatalPollError(K))throw K}let X=$-(Date.now()-Q);if(X<=0)throw Error(`waitForNavigation timed out after ${$}ms`);await D0(Math.min(30,X))}}async waitForTimeout(_){await D0(_)}async pause(){if(this.closed)return;let _=process.env.PWDEBUG?.trim(),$=Boolean(_&&_!=="0"&&_.toLowerCase()!=="false"),Z=process.env.PLAYRIGHT_PAUSE_FILE?.trim()||"",Q=process.env.PLAYRIGHT_HEADED==="1",G=Boolean(process.stdin&&process.stdin.isTTY),Y=Boolean(process.env.CI&&process.env.CI!=="0"&&process.env.CI.toLowerCase()!=="false");if(!($||Boolean(Z)||Q&&G&&!Y)){process.stderr.write(`[playright] page.pause() skipped in non-interactive headless mode (run with --debug or PWDEBUG=1 to pause)
`);return}let X=this.url(),K=[];if(G)K.push("press ENTER in this terminal");if(Q)K.push('click "Resume" in the browser');if(Z)K.push(`create "${Z}"`);let N=K.length>0?K.join(", or "):"press Ctrl+C to abort";if(process.stderr.write(`[playright] Paused at ${X} — ${N} to resume.
`),Z&&n1.existsSync(Z)){process.stderr.write(`[playright] Resuming execution (resume signal file present).
`);return}let V=!1;if(Q||$)try{V=await this.evaluate(`(() => {
            window.__playrightPauseResumed = false;
            const existing = document.getElementById('__playright_pause_banner__');
            if (existing) existing.remove();
            if (!document.body) return false;
            const bar = document.createElement('div');
            bar.id = '__playright_pause_banner__';
            bar.setAttribute(
              'style',
              'position:fixed;top:12px;right:12px;z-index:2147483647;display:flex;align-items:center;gap:10px;' +
              'padding:8px 12px;border-radius:999px;background:#0b1120;color:#f8fafc;' +
              'border:1px solid #10b981;box-shadow:0 8px 24px rgba(0,0,0,0.45);' +
              'font:600 12px/1 ui-sans-serif,-apple-system,BlinkMacSystemFont,sans-serif;'
            );
            const label = document.createElement('span');
            label.textContent = 'PlayRight Paused';
            const btn = document.createElement('button');
            btn.type = 'button';
            btn.textContent = 'Resume';
            btn.setAttribute(
              'style',
              'cursor:pointer;border:none;border-radius:999px;padding:5px 12px;' +
              'background:#10b981;color:#042f2e;font:700 12px/1 ui-sans-serif,sans-serif;'
            );
            btn.addEventListener('click', () => {
              window.__playrightPauseResumed = true;
              bar.remove();
            });
            bar.appendChild(label);
            bar.appendChild(btn);
            document.body.appendChild(bar);
            return true;
          })()`)}catch{V=!1}if(!G&&!Z&&!V){process.stderr.write(`[playright] page.pause() skipped: no interactive resume channel available (no TTY, no PLAYRIGHT_PAUSE_FILE, and browser banner unavailable)
`);return}let W=null,L=null,T=null,B=!1,z=()=>{if(W)clearInterval(W),W=null;if(L)clearInterval(L),L=null;if(T&&process.stdin)process.stdin.off("data",T),T=null;if(B&&process.stdin)process.stdin.pause(),B=!1};try{await P0(new Promise((M)=>{let H=!1,R=()=>{if(H)return;H=!0,z(),M()};if(Z)W=setInterval(()=>{if(this.closed||n1.existsSync(Z))R()},50);if(G&&process.stdin)T=(C)=>{let f=typeof C==="string"?C:C.toString("utf8");if(f.includes(`
`)||f.includes("\r"))R()},process.stdin.on("data",T),process.stdin.resume(),B=!0;if(V){let C=!1;L=setInterval(()=>{if(H||C)return;if(this.closed){R();return}C=!0,this.evaluate("Boolean(window.__playrightPauseResumed)").then((f)=>{if(f)R()}).catch(()=>{if(this.closed)R()}).finally(()=>{C=!1})},250)}}))}finally{if(z(),V&&!this.closed)await this.evaluate("(() => { const el = document.getElementById('__playright_pause_banner__'); if (el) el.remove(); })()").catch(()=>{return});process.stderr.write(`[playright] Resuming execution.
`)}}async waitForLoadState(_="load",$){await this.waitDialogReady(),await this.client.send(this.sessionId,"wait_for_load_state",{state:_,timeout_ms:this.resolveNavTimeout($?.timeout)})}async emulateMedia(_={}){let $=(Z)=>Z===null?"null":Z;await this.client.send(this.sessionId,"emulate_media",{media:$(_.media),color_scheme:$(_.colorScheme),reduced_motion:$(_.reducedMotion),forced_colors:$(_.forcedColors),contrast:$(_.contrast)})}makeStartedRequest(_,$,Z){let Q=String(Z.method??"GET"),G=d1(Z.request_headers),Y=typeof Z.request_id==="string"?Z.request_id:void 0,J=typeof Z.resource_type==="string"&&Z.resource_type?Z.resource_type:"fetch",X=null;return B1({url:()=>_,method:()=>Q,headers:()=>G,postData:()=>typeof Z.post_data==="string"?Z.post_data:null,resourceType:()=>J,response:()=>{return X??=this.waitForRequestOutcome($,_,Q,Y),X},failure:()=>null})}async waitForRequestOutcome(_,$,Z,Q){let G=this.defaultTimeout,Y=G===0?1/0:Date.now()+G,J=_;while(!this.closed&&Date.now()<Y){let K=(await this.client.send(this.sessionId,"get_network",{errors_only:!1,clear:!1,limit:200,since_seq:J,include_started:!1},{privileged:!0})).data?.payload??[];for(let N of K){let V=typeof N.seq==="number"?N.seq:0;if(V>J)J=V;let W=N.kind,L=typeof W.request_id==="string"?W.request_id:void 0,T=Q!==void 0&&L!==void 0&&L===Q,B=String(W.url??"")===$&&String(W.method??"GET")===Z;if(!T&&!B)continue;if(W.type==="http_request"||W.type==="http_failure")return this.makeNetworkResponse(String(W.url??$),Number(W.status??0),W);if(W.type==="request_failed")return null}await this.waitForTimeout(30)}return null}makeNetworkResponse(_,$,Z){let Q=typeof Z.request_id==="string"?Z.request_id:void 0,G=Z.body_preview!=null?String(Z.body_preview):void 0,Y=null,J=()=>{return Y??=(async()=>{if(Q){let B=(await this.client.send(this.sessionId,"response_body",{request_id:Q})).data?.payload;return Buffer.from(B?.body??"",B?.base64?"base64":"utf8")}if(G!==void 0)return Buffer.from(G,"utf8");throw Error(`Response body for ${_} is not available on this engine.`)})(),Y},X=async()=>Buffer.from(await J()).toString("utf8"),K=d1(Z.response_headers),N=String(Z.method??"GET"),V=typeof Z.resource_type==="string"&&Z.resource_type?Z.resource_type:"fetch",W,L=B1({url:()=>_,method:()=>N,headers:()=>d1(Z.request_headers),postData:()=>typeof Z.post_data==="string"?Z.post_data:null,resourceType:()=>V,response:async()=>W});return W={url:()=>_,status:()=>$,statusText:()=>String(Z.status_text??""),ok:()=>$===0||$>=200&&$<300,headers:()=>({...K}),...j_(()=>K),request:()=>L,body:J,text:X,json:async()=>JSON.parse(await X())},W}makeDocumentResponse(_){let $=this.currentUrl;if(typeof _!=="number"&&!/^https?:/i.test($))return null;let Z=typeof _==="number"?_:200,Q=()=>this.content(),G,Y=B1({url:()=>$,method:()=>"GET",headers:()=>({}),postData:()=>null,resourceType:()=>"document",response:async()=>G});return G={url:()=>$,status:()=>Z,statusText:()=>"",ok:()=>Z>=200&&Z<300,headers:()=>({}),...j_(()=>({})),request:()=>Y,body:async()=>Buffer.from(await Q(),"utf8"),text:Q,json:async()=>{let J=await Q();try{return JSON.parse(J)}catch{return JSON.parse(await this.evaluate(()=>document.documentElement.innerText))}}},G}async waitForResponse(_,$){let Z=this.resolveActionTimeout($?.timeout,15000),Q=this.lastWaitResponseSeq,G=Date.now();while(!this.closed&&(Z===0||Date.now()-G<Z)){let J=(await this.client.send(this.sessionId,"get_network",{errors_only:!1,clear:!1,limit:200,since_seq:Q,include_started:!1})).data?.payload??[];for(let X=0;X<J.length;X++){let K=J[X],N=typeof K.seq==="number"?K.seq:0;if(N<=Q||this.claimedResponseSeqs.has(N))continue;let V=K.kind;if(V.type!=="http_request"&&V.type!=="http_failure")continue;let W=String(V.url??"");if(!W)continue;let L=Number(V.status),T=this.makeNetworkResponse(W,L,V);if((typeof _==="function"?await _(T):M1(W,_))&&!this.claimedResponseSeqs.has(N)){if(this.claimedResponseSeqs.add(N),N>this.lastWaitResponseSeq)this.lastWaitResponseSeq=N;return T}}await this.waitForTimeout(30)}throw Error(`waitForResponse timed out after ${Z}ms`)}async waitForRequest(_,$){let Z=this.resolveActionTimeout($?.timeout,15000),Q=this.lastWaitRequestSeq,G=Date.now();while(!this.closed&&(Z===0||Date.now()-G<Z)){let J=(await this.client.send(this.sessionId,"get_network",{errors_only:!1,clear:!1,limit:200,since_seq:Q,include_started:!0})).data?.payload??[];for(let X=0;X<J.length;X++){let K=J[X],N=typeof K.seq==="number"?K.seq:0;if(N<=Q||this.claimedRequestSeqs.has(N))continue;let V=K.kind;if(V.type!=="request_started")continue;let W=String(V.url??"");if(!W)continue;let L=this.makeStartedRequest(W,N,V);if((typeof _==="function"?await _(L):M1(W,_))&&!this.claimedRequestSeqs.has(N)){if(this.claimedRequestSeqs.add(N),N>this.lastWaitRequestSeq)this.lastWaitRequestSeq=N;return L}}await this.waitForTimeout(30)}throw Error(`waitForRequest timed out after ${Z}ms`)}async flushNetworkNow(){if(this.networkFeed.active&&!this.closed)await this.flushNetwork()}async flushHarRecorders(){if(this.harRecorders.length===0)return;let _=this.harRecorders.splice(0);for(let $ of _)await $.flush()}async route(_,$){this.routes.push({matcher:_,cdpPattern:h$(_),handler:$}),await this.syncFetchPatterns()}async routeFromHAR(_,$){let Z=$?.url??"**/*";if($?.update){let G=s0.fromRouteUpdateOptions(_,$,this.browserContext?.engineName);this.harRecorders.push(G),await this.route(Z,(Y,J)=>G.handleUpdateRoute(Y,J));return}let Q=await A1.create(_,$);await this.route(Z,(G,Y)=>Q.handleRoute(G,Y))}getOrCreateWsRouteManager(){if(!this.wsRouteManager)this.wsRouteManager=new q_(()=>this.browserContext?.wsRouteEntries()??[],M1);return this.wsRouteManager}async ensureWsRouteInstalled(_=!1){if(this.wsRouteInstalled)return;this.wsRouteInstalled=!0;let $=this.getOrCreateWsRouteManager();try{if(!this.hasExposedBinding(u1))await this.registerExposedBinding(u1,(Z,Q,G)=>$.handleBridgeCall(Q,G??{}),!1,!1);if(!_)await this.addInitScript(c1);await this.evaluate(c1).catch(()=>{return})}catch(Z){throw this.wsRouteInstalled=!1,Z}}async routeWebSocket(_,$){if(typeof $!=="function")throw Error("page.routeWebSocket: handler must be a function");this.getOrCreateWsRouteManager().addPageRoute({matcher:_,handler:$}),await this.ensureWsRouteInstalled(!1)}async unroute(_,$){this.routes=this.routes.filter((Z)=>!g$(Z.matcher,_)||$!==void 0&&Z.handler!==$),await this.syncFetchPatterns()}async unrouteAll(){this.routes=[],await this.syncFetchPatterns()}handlerChain(_){let $=this.browserContext?this.browserContext.routeEntries():[];return[...this.routes].reverse().concat([...$].reverse()).filter((Z)=>M1(_,Z.matcher))}async syncFetchPatterns(){let _=this.browserContext?this.browserContext.routeEntries():[],$=[...this.routes,..._];if($.length===0&&!this.routeClient)return;if(!this.routeClient)this.routeClient=new u(this.socketPath);let Z=Array.from(new Set($.map((Q)=>Q.cdpPattern)));if(this.routeControlClient??=new u(this.socketPath),await this.routeControlClient.send(this.sessionId,"set_network_routes",{patterns:Z}),Z.length>0&&!this.routeLoopActive)this.routeLoopActive=!0,this.runRouteLoop();else if(Z.length===0)this.routeLoopActive=!1}async runRouteLoop(){let _=this.routeClient;while(this.routeLoopActive&&_&&this.routeClient===_)try{let Z=(await _.send(this.sessionId,"poll_route_intercept",{timeout_ms:200})).data?.payload;if(!Z)continue;let Q=!1,G={},Y=!1,J=null,X=(W)=>{if(Q||Y)throw Error("Route is already handled!");if(Y=!0,W)Q=!0;J?.(W)},N=B1({url:()=>G.url??Z.url,method:()=>G.method??Z.method,headers:()=>G.headers??Z.headers??{},postData:()=>G.postData!==void 0?typeof G.postData==="string"?G.postData:Buffer.from(G.postData).toString("utf8"):Z.post_data??null,resourceType:()=>Z.resource_type}),V={request:()=>N,fetch:async(W)=>{let L=l1(this.browserContext),T=Object.keys(N.headers()).some((z)=>z.toLowerCase()==="cookie");return new n0({cookies:{headerFor:async(z)=>{if(T||this.browserContext.engineName!=="webkit"&&this.browserContext.engineName!=="ios-safari")return;let M=new u(this.socketPath);try{return((await M.send(this.sessionId,"context_get_cookies",{urls:[z]})).data?.payload??[]).map((f)=>`${f.name}=${f.value}`).join("; ")||void 0}catch{return}finally{M.close()}},store:async(z,M)=>{L.store(z,M).catch(()=>{})},storageState:(z)=>L.storageState(z)}}).fetch(W?.url??N.url(),{method:W?.method??N.method(),headers:W?.headers??N.headers(),data:W?.postData??N.postData()??void 0,maxRedirects:W?.maxRedirects,timeout:W?.timeout})},fallback:async(W)=>{if(Q||Y)throw Error("Route is already handled!");G={...G,...W??{}},X(!1)},fulfill:async(W)=>{X(!0);let L=W?.response,T={};for(let[M,H]of Object.entries(L?.headers()??{})){if(/^(content-length|content-encoding|transfer-encoding)$/i.test(M))continue;T[M.toLowerCase()]=H}let B=W?.headers?Object.fromEntries(Object.entries(W.headers).map(([M,H])=>[M.toLowerCase(),String(H)])):T;if(L&&W?.body===void 0&&W?.json===void 0)W={...W,body:new Uint8Array(await L.body())};let z="";if(W?.contentType)B["content-type"]=W.contentType;if(W?.json!==void 0){let M=JSON.stringify(W.json);if(!W.contentType)B["content-type"]="application/json";z=Buffer.from(M,"utf8").toString("base64")}else if(W?.body!==void 0)z=W.body instanceof Uint8Array?Buffer.from(W.body).toString("base64"):Buffer.from(W.body,"utf8").toString("base64");await _.send(this.sessionId,"resolve_route_intercept",{intercept_id:Z.intercept_id,resolution:{resolution:"fulfill",status:W?.status??L?.status()??200,headers:B,body_base64:z}})},abort:async(W)=>{let L=z6(W);X(!0),await _.send(this.sessionId,"resolve_route_intercept",{intercept_id:Z.intercept_id,resolution:{resolution:"abort",error_reason:L}})},continue:async(W)=>{X(!0),W={...G,...W??{}};let L=W?.postData!==void 0?W.postData instanceof Uint8Array?Buffer.from(W.postData).toString("base64"):Buffer.from(W.postData,"utf8").toString("base64"):void 0;await _.send(this.sessionId,"resolve_route_intercept",{intercept_id:Z.intercept_id,resolution:{resolution:"continue",url:W?.url,method:W?.method,headers:W?.headers,post_data_base64:L}})}};(async()=>{try{for(let W of this.handlerChain(Z.url)){Y=!1;let L=new Promise((T)=>{J=T});if(await W.handler(V,N),await L)break}if(J=null,Y=!1,!Q)await V.continue()}catch{if(J=null,Y=!1,!Q)try{await V.continue()}catch{}}})()}catch{break}}async cleanup(){H1(this.sessionId,null),this.client.setSessionSlowMo(this.sessionId,void 0),this.routeLoopActive=!1,this.dialogLoopActive=!1,this.popupLoopActive=!1,this.dialogEnablePromise=null,this.dialogWaiters=[],this.fileChooserLoopActive=!1,this.fileChooserEnablePromise=null,this.fileChooserWaiters=[],this.popupWaiters=[],this.locatorHandlers=[],this.activeLocatorHandlerEntry=null;let _=this.routeClient;this.routeClient=null;let $=this.routeControlClient;if(this.routeControlClient=null,$)try{await Promise.race([$.send(this.sessionId,"set_network_routes",{patterns:[]},{privileged:!0}),new Promise((X)=>setTimeout(X,500))])}catch{}finally{$.close()}_?.close();let Z=this.dialogControlClient;if(this.dialogControlClient=null,Z)try{await Promise.race([Z.send(this.sessionId,"set_dialog_interception",{enabled:!1}),new Promise((X)=>setTimeout(X,500))])}catch{}finally{Z.close()}let Q=this.dialogPollClient;this.dialogPollClient=null,Q?.close();let G=this.fileChooserControlClient;if(this.fileChooserControlClient=null,G)try{await Promise.race([G.send(this.sessionId,"set_file_chooser_interception",{enabled:!1}),new Promise((X)=>setTimeout(X,500))])}catch{}finally{G.close()}let Y=this.fileChooserPollClient;this.fileChooserPollClient=null,Y?.close(),this.wsRouteManager?.dispose(),this.wsRouteManager=null,this.stopBindingLoop(),this.stopWorkerFeed();for(let X of this.knownWorkers.values())X.markClosed();this.knownWorkers.clear(),this.stopConsoleFeed(),this.stopNetworkFeed(),this.stopFrameFeed(),this.stopDownloadFeed();let J=this.popupClient;if(this.popupClient=null,J?.close(),await this.finalizeVideo(),this.ownsClient)this.client.close()}video(){return this.videoImpl}videoHandle(){return this.videoImpl}async finalizeVideo(){if(!this.videoImpl)return;if(this.videoStopPromise){await this.videoStopPromise;return}let _=this.videoImpl;this.videoStopPromise=(async()=>{if(_.isFinalized())return;let $=new u(this.socketPath);try{let Q=(await Promise.race([$.send(this.sessionId,"stop_video",void 0,{privileged:!0}),new Promise((G)=>setTimeout(()=>G(null),15000))]))?.data?.payload;if(Q&&typeof Q.path==="string"&&Q.path.length>0){_.markFinalized(Q.path);return}if(n1.existsSync(_.targetPath))_.markFinalized(_.targetPath);else _.markFailed(Error(`Video recording timed out before finalizing ${_.targetPath}`))}catch(Z){if(n1.existsSync(_.targetPath))_.markFinalized(_.targetPath);else _.markFailed(Z instanceof Error?Z:Error(String(Z)))}finally{$.close()}})(),await this.videoStopPromise}markClosed(){if(this.closed)return;this.closed=!0,H1(this.sessionId,null),this.stopFileChooserLoop(),this.wsRouteManager?.dispose(),this.wsRouteManager=null,this.stopBindingLoop(),this.stopWorkerFeed();for(let _ of this.knownWorkers.values())_.markClosed();this.knownWorkers.clear(),this.stopConsoleFeed(),this.stopNetworkFeed(),this.stopFrameFeed(),this.stopDownloadFeed(),this.browserContext?.unregisterPage(this),this.emit("close")}async close(){if(this.closed)return;if(await this.flushNetworkNow().catch(()=>{return}),await this.flushHarRecorders(),this.closed=!0,H1(this.sessionId,null),this.browserContext?.unregisterPage(this),await this.cleanup(),!this.isPrimary){let _=new u(this.socketPath);try{await Promise.race([_.send("default","close_session",{target_session:this.sessionId,all:!1}),new Promise(($)=>setTimeout($,500))])}catch{}finally{_.close()}}this.emit("close")}async screenshot(_){let $=F_(_),Q=(await this.client.send(this.sessionId,"locator_query",{query:$,..._?.timeout!==void 0?{timeout_ms:_.timeout}:{}})).data?.payload,G=Buffer.from(Q.base64,"base64");if(_?.path)await Z0.mkdir(T0.dirname(_.path),{recursive:!0}),await Z0.writeFile(_.path,G);return G}async captureTraceScreenshot(){if(this.closed)return null;try{let _=F_({type:"jpeg",quality:60});_.trace_frame=!0;let Z=(await this.client.send(this.sessionId,"locator_query",{query:_,timeout_ms:2000})).data?.payload;return Z?.base64?Buffer.from(Z.base64,"base64"):null}catch{return null}}async captureTraceHtml(){if(this.closed)return null;try{let _=await this.client.send(this.sessionId,"locator_query",{query:{query:"page_content"},timeout_ms:2000});return typeof _.data?.payload==="string"?_.data.payload:String(_.data?.payload??"")}catch{return null}}async flushTelemetryForTrace(){if(this.closed)return;if(await this.flushNetworkNow().catch(()=>{return}),this.consoleFeed.active)await this.flushConsole().catch(()=>{return})}async pdf(_){let $=(J)=>J===void 0?void 0:typeof J==="number"?`${J}px`:J,Z={};if(_){if(_.scale!==void 0)Z.scale=_.scale;if(_.displayHeaderFooter!==void 0)Z.display_header_footer=_.displayHeaderFooter;if(_.headerTemplate!==void 0)Z.header_template=_.headerTemplate;if(_.footerTemplate!==void 0)Z.footer_template=_.footerTemplate;if(_.printBackground!==void 0)Z.print_background=_.printBackground;if(_.landscape!==void 0)Z.landscape=_.landscape;if(_.pageRanges!==void 0)Z.page_ranges=_.pageRanges;if(_.format!==void 0)Z.format=_.format;if(_.width!==void 0)Z.width=$(_.width);if(_.height!==void 0)Z.height=$(_.height);if(_.margin!==void 0)Z.margin={..._.margin.top!==void 0?{top:$(_.margin.top)}:{},..._.margin.right!==void 0?{right:$(_.margin.right)}:{},..._.margin.bottom!==void 0?{bottom:$(_.margin.bottom)}:{},..._.margin.left!==void 0?{left:$(_.margin.left)}:{}};if(_.preferCSSPageSize!==void 0)Z.prefer_css_page_size=_.preferCSSPageSize;if(_.outline!==void 0)Z.outline=_.outline;if(_.tagged!==void 0)Z.tagged=_.tagged}let G=(await this.client.send(this.sessionId,"page_pdf",Z)).data?.payload,Y=Buffer.from(G.base64,"base64");if(_?.path)await Z0.mkdir(T0.dirname(_.path),{recursive:!0}),await Z0.writeFile(_.path,Y);return Y}on(_,$){if(this.emitter.addEventListener(_,$,!1),_==="dialog")this.ensureDialogLoop();else if(_==="filechooser")this.ensureFileChooserLoop();else if(_==="worker")this.ensureWorkerFeed();else if(_==="popup")this.ensurePopupLoop();else if(_==="console"||_==="pageerror")this.ensureConsoleFeed();else if(_==="request"||_==="response"||_==="requestfinished"||_==="requestfailed")this.ensureNetworkFeed();else if(_==="frameattached"||_==="framenavigated"||_==="framedetached")this.ensureFrameFeed();else if(_==="download")this.ensureDownloadFeed()}once(_,$){if(this.emitter.addEventListener(_,$,!0),_==="dialog")this.ensureDialogLoop();else if(_==="filechooser")this.ensureFileChooserLoop();else if(_==="worker")this.ensureWorkerFeed();else if(_==="popup")this.ensurePopupLoop();else if(_==="console"||_==="pageerror")this.ensureConsoleFeed();else if(_==="request"||_==="response"||_==="requestfinished"||_==="requestfailed")this.ensureNetworkFeed();else if(_==="frameattached"||_==="framenavigated"||_==="framedetached")this.ensureFrameFeed();else if(_==="download")this.ensureDownloadFeed()}off(_,$){if(this.emitter.removeEventListener(_,$),(_==="console"||_==="pageerror")&&!this.hasConsoleListeners())this.stopConsoleFeed();if((_==="request"||_==="response"||_==="requestfinished"||_==="requestfailed")&&!this.hasNetworkListeners())this.stopNetworkFeed();if((_==="frameattached"||_==="framenavigated"||_==="framedetached")&&!this.hasFrameListeners())this.stopFrameFeed();if(_==="download"&&!this.hasDownloadConsumers())this.stopDownloadFeed();if(_==="worker"&&!this.hasWorkerListeners())this.stopWorkerFeed();if(_==="filechooser"&&!this.hasFileChooserConsumers())this.stopFileChooserLoop();if(_==="dialog"&&!this.hasDialogConsumers()){this.dialogLoopActive=!1,this.dialogEnablePromise=null;let Z=this.dialogPollClient;if(this.dialogPollClient=null,Z?.close(),this.dialogControlClient)this.dialogControlClient.send(this.sessionId,"set_dialog_interception",{enabled:!1}).catch(()=>{return})}else if(_==="popup"&&!this.hasPopupConsumers()){this.popupLoopActive=!1;let Z=this.popupClient;this.popupClient=null,Z?.close()}}addListener(_,$){this.on(_,$)}removeListener(_,$){this.off(_,$)}removeAllListeners(_){let $=_!==void 0?[_]:this.emitter.eventNames();for(let Z of $){for(let Q of this.emitter.listenersFor(Z))this.off(Z,Q);this.emitter.removeAllEventListeners(Z)}}async waitForEvent(_,$){let Z=typeof $==="function"?$:$?.predicate,Q=typeof $==="function"?void 0:$?.timeout,G=this.resolveActionTimeout(Q);if(_==="filechooser")return await P0(new Promise((Y,J)=>{let X=!1,K=(L)=>{if(X)return;if(X=!0,V)clearTimeout(V);this.fileChooserWaiters=this.fileChooserWaiters.filter((T)=>T!==W),Y(L)},N=(L)=>{if(X)return;if(X=!0,V)clearTimeout(V);this.fileChooserWaiters=this.fileChooserWaiters.filter((T)=>T!==W),J(L)},V=G===0?null:setTimeout(()=>{N(Error(`waitForEvent('filechooser') timed out after ${G}ms`))},G),W=async(L)=>{if(X)return;if(!Z){K(L);return}try{if(await Promise.resolve(Z(L)))K(L)}catch(T){N(T)}};this.fileChooserWaiters.push(W),this.ensureFileChooserLoop()}));if(_==="dialog")return await this.ensureDialogLoop(),await P0(new Promise((Y,J)=>{let X=!1,K=G===0?null:setTimeout(()=>{if(X)return;X=!0,this.dialogWaiters=this.dialogWaiters.filter((V)=>V!==N),J(Error(`waitForEvent('dialog') timed out after ${G}ms`))},G),N=(V)=>{if(X)return;if(X=!0,K)clearTimeout(K);Y(V)};this.dialogWaiters.push(N)}));if(_==="popup")return this.ensurePopupLoop(),await P0(new Promise((Y,J)=>{let X=!1,K=G===0?null:setTimeout(()=>{if(X)return;X=!0,this.popupWaiters=this.popupWaiters.filter((V)=>V!==N),J(Error(`waitForEvent('popup') timed out after ${G}ms`))},G),N=(V)=>{if(X)return;if(X=!0,K)clearTimeout(K);Y(V)};this.popupWaiters.push(N)}));return await P0(new Promise((Y,J)=>{let X=!1,K=(L)=>{if(X)return;if(X=!0,W)clearTimeout(W);this.off(_,V),Y(L)},N=(L)=>{if(X)return;if(X=!0,W)clearTimeout(W);this.off(_,V),J(L)},V=(...L)=>{if(X)return;let T=L.length<=1?L[0]:L;if(!Z){K(T);return}Promise.resolve(Z(T)).then((B)=>{if(B)K(T)}).catch((B)=>N(B))},W=G===0?null:setTimeout(()=>{N(Error(`waitForEvent('${_}') timed out after ${G}ms`))},G);this.on(_,V)}))}attachContextForwarder(_,$,Z=!1){if(this.emitter.addEventListener(_,$,!1),_==="dialog")this.ensureDialogLoop();else if(_==="popup")this.ensurePopupLoop();else if(_==="console"||_==="pageerror")this.ensureConsoleFeed(Z);else if(_==="request"||_==="response"||_==="requestfinished"||_==="requestfailed")this.ensureNetworkFeed(Z);else if(_==="download")this.ensureDownloadFeed()}async addLocatorHandler(_,$,Z){if(!U_(_))throw Error("page.addLocatorHandler: locator must be a PlayRight Locator");if(_.sessionId!==this.sessionId)throw Error("page.addLocatorHandler: locator must belong to the same Page");if(typeof $!=="function")throw Error("page.addLocatorHandler: handler must be a function");let Q=Z?.times;if(Q!==void 0){if(typeof Q!=="number"||!Number.isFinite(Q)||Q<0)throw Error(`page.addLocatorHandler: times must be a non-negative number, got ${String(Q)}`);if(Q===0)return}this.locatorHandlers.push({locator:_,chainKey:JSON.stringify(_.chain),handler:$,noWaitAfter:!!Z?.noWaitAfter,remainingTimes:Q,runningPromise:null})}async removeLocatorHandler(_){if(!U_(_))throw Error("page.removeLocatorHandler: locator must be a PlayRight Locator");let $=JSON.stringify(_.chain),Z=[];this.locatorHandlers=this.locatorHandlers.filter((Q)=>{if(Q.chainKey===$)return Z.push(Q),!1;return!0});for(let Q of Z)if(Q.runningPromise&&Q!==this.activeLocatorHandlerEntry)await Q.runningPromise.catch(()=>{return})}async runLocatorHandlers(_,$){if(this.activeLocatorHandlerEntry!==null||this.locatorHandlers.length===0||this.closed)return!1;let Z=!1;while(!this.closed&&this.locatorHandlers.length>0&&Date.now()<_){let Q=!1,G=[...this.locatorHandlers];for(let Y of G){if(!this.locatorHandlers.includes(Y))continue;if(Y.noWaitAfter&&$.has(Y))continue;if(Date.now()>=_)break;if(!await Y.locator.isVisible())continue;if(!this.locatorHandlers.includes(Y))continue;if(Y.remainingTimes!==void 0){if(Y.remainingTimes-=1,Y.remainingTimes<=0)this.locatorHandlers=this.locatorHandlers.filter((K)=>K!==Y)}if(Y.noWaitAfter)$.add(Y);Z=!0,Q=!0,this.activeLocatorHandlerEntry=Y;let X;Y.runningPromise=new Promise((K)=>{X=K});try{if(await Y.handler(Y.locator),!Y.noWaitAfter){let K=Math.max(1,_-Date.now());await Y.locator.waitFor({state:"hidden",timeout:K})}}finally{this.activeLocatorHandlerEntry=null,Y.runningPromise=null,X()}}if(!Q)break}return Z}locatorHandlerHooks={hasLocatorHandlers:()=>this.locatorHandlers.length>0,isRunningLocatorHandler:()=>this.activeLocatorHandlerEntry!==null,runLocatorHandlers:(_,$)=>this.runLocatorHandlers(_,$)};rootLocator(){return this.cachedRootLocator??=new y$(this.client,this.sessionId,[],()=>this.defaultTimeout,this.settleMode,()=>this.waitDialogReady(),(_)=>{this.currentUrl=_},this.locatorHandlerHooks,this.handleHost(),this,()=>this.hasExplicitActionTimeout())}frameLocator(_){return new b$(this.locator(_))}async dragAndDrop(_,$,Z){await this.locator(_).dragTo(this.locator($),Z)}locator(_,$){return this.rootLocator().locator(_,$)}getByRole(_,$){return this.rootLocator().getByRole(_,$)}getByText(_,$){return this.rootLocator().getByText(_,$)}getByLabel(_,$){return this.rootLocator().getByLabel(_,$)}getByPlaceholder(_,$){return this.rootLocator().getByPlaceholder(_,$)}getByAltText(_,$){return this.rootLocator().getByAltText(_,$)}getByTitle(_,$){return this.rootLocator().getByTitle(_,$)}getByTestId(_){return this.rootLocator().getByTestId(_)}}var C0=new Set(["console","pageerror","dialog","request","response","requestfinished","requestfailed"]);class p1{request;primaryPage;openPages;recordedVideos=[];emitter=new Y1;pageForwarders=new Map;primaryDeferred=!1;contextRoutes=[];harRecorders=[];contextWsRoutes=[];contextWsInitScriptAdded=!1;contextBindings=new Map;clockImpl=null;tracingImpl=null;defaultTimeoutOverride;defaultNavigationTimeoutOverride;engineName="chromium";setDefaultTimeout(_){this.defaultTimeoutOverride=_}setDefaultNavigationTimeout(_){this.defaultNavigationTimeoutOverride=_}getDefaultTimeoutOverride(){return this.defaultTimeoutOverride}getDefaultNavigationTimeoutOverride(){return this.defaultNavigationTimeoutOverride}get clock(){if(!this.clockImpl)this.clockImpl=new K_({addInitScript:(_)=>this.addInitScript(_),pages:()=>this.openPages.filter((_)=>!_.isClosed()).map((_)=>({evaluate:($)=>_.evaluate($)})),browserName:()=>this.engineName});return this.clockImpl}get tracing(){if(!this.tracingImpl)this.tracingImpl=new D_({engineName:this.engineName,pagesForTrace:()=>this.openPages,ownsTarget:(_)=>{if(_===this||_===this.request)return!0;if(_&&typeof _==="object"){let $=_.sessionId;if(typeof $==="string")return this.openPages.some((Q)=>Q.sessionId===$);let Z=_.page;if(typeof Z==="function"){let Q=Z.call(_);return this.openPages.includes(Q)}}return!1},pageIdForTarget:(_)=>{if(_&&typeof _==="object"){let $=_.sessionId;if(typeof $==="string")return`page@${$}`;let Z=_.page;if(typeof Z==="function"){let Q=Z.call(_);if(Q&&typeof Q.sessionId==="string")return`page@${Q.sessionId}`}}return},subscribeTraceEvents:(_)=>{return this.on("console",_.onConsole),this.on("pageerror",_.onPageError),this.on("response",_.onResponse),this.on("requestfailed",_.onRequestFailed),()=>{this.off("console",_.onConsole),this.off("pageerror",_.onPageError),this.off("response",_.onResponse),this.off("requestfailed",_.onRequestFailed)}}});return this.tracingImpl}isTracingActive(){return this.tracingImpl?.isActive()??!1}closeHook=null;closed=!1;knownServiceWorkers=new Map;serviceWorkersQueried=!1;serviceWorkerFeed;routeEntries(){return this.contextRoutes}wsRouteEntries(){return this.contextWsRoutes}async route(_,$){this.contextRoutes.push({matcher:_,cdpPattern:h$(_),handler:$}),await this.syncPageRoutes()}async routeFromHAR(_,$){let Z=$?.url??"**/*";if($?.update){let G=s0.fromRouteUpdateOptions(_,$,this.engineName);this.harRecorders.push(G),await this.route(Z,(Y,J)=>G.handleUpdateRoute(Y,J));return}let Q=await A1.create(_,$);await this.route(Z,(G,Y)=>Q.handleRoute(G,Y))}startHarRecording(_,$){let Z=s0.fromRecordHarOptions(_,$,this.engineName);this.harRecorders.push(Z),this.on("response",(Q)=>Z.recordResponseEvent(Q))}async routeWebSocket(_,$){if(typeof $!=="function")throw Error("browserContext.routeWebSocket: handler must be a function");if(this.contextWsRoutes.push({matcher:_,handler:$}),!this.contextWsInitScriptAdded)this.contextWsInitScriptAdded=!0,await this.addInitScript(c1);for(let Z of this.openPages)if(!Z.isClosed())await Z.ensureWsRouteInstalled(!0)}async unroute(_,$){this.contextRoutes=this.contextRoutes.filter((Z)=>!g$(Z.matcher,_)||$!==void 0&&Z.handler!==$),await this.syncPageRoutes()}async unrouteAll(){this.contextRoutes=[],await this.syncPageRoutes()}async syncPageRoutes(){for(let _ of this.openPages)if(!_.isClosed())await _.syncFetchPatterns()}deferPrimaryPage(){this.primaryDeferred=!0}onClose(_){this.closeHook=_}isClosed(){return this.closed}constructor(_){this.primaryPage=_,this.openPages=[_];let $=_.videoHandle();if($)this.recordedVideos.push($);if(_.initOptions.actionTimeout!==void 0)this.defaultTimeoutOverride=_.initOptions.actionTimeout;if(_.initOptions.navigationTimeout!==void 0)this.defaultNavigationTimeoutOverride=_.initOptions.navigationTimeout;this.serviceWorkerFeed=new X1({socketPath:_.socketPath,isClosed:()=>this.closed||this.primaryPage.isClosed(),onPoll:async(Z)=>{let Q=await Z.send(this.primaryPage.sessionId,"list_service_workers");this.reconcileServiceWorkers(Q.data?.payload)}}),_.setBrowserContext(this)}videos(){return[...this.recordedVideos]}async attachChildSession(_,$,Z=null,Q=null){let G=this.openPages.find((K)=>K.sessionId===_);if(G)return G;let Y=new u(this.primaryPage.socketPath),J=new t0(Y,this.primaryPage.socketPath,_,{...this.primaryPage.initOptions,ownsClient:!0,isPrimary:!1,viewport:$,opener:Z,videoPath:Q}),X=J.videoHandle();if(X)this.recordedVideos.push(X);J.setBrowserContext(this),this.openPages.push(J);try{let K=await J.client.send(J.sessionId,"locator_query",{query:{query:"page_url"}});if(K.data?.payload)J.setKnownUrl(String(K.data.payload))}catch{}if(this.contextRoutes.length>0)await J.syncFetchPatterns();if(this.contextWsRoutes.length>0)await J.ensureWsRouteInstalled(!0);for(let[K,N]of this.contextBindings)await J.registerExposedBinding(K,N.callback,N.needsHandle,!0);if(this.attachAllForwardersToPage(J,!0),this.emit("page",J),this.hasPageWaiters())J.ensurePopupLoop();return J}hasListeners(_){return this.emitter.hasListeners(_)}activePages(){return this.openPages.filter((_)=>!_.isClosed()&&!(this.primaryDeferred&&_===this.primaryPage))}attachForwarder(_,$,Z){if(!C0.has($)||_.isClosed())return;let Q=this.pageForwarders.get(_);if(!Q)Q=new Map,this.pageForwarders.set(_,Q);if(Q.has($))return;let G=$==="dialog"?(Y)=>this.emitAsync("dialog",Y):(...Y)=>this.emit($,...Y);Q.set($,G),_.attachContextForwarder($,G,Z)}attachAllForwardersToPage(_,$){for(let Z of C0)if(this.hasListeners(Z))this.attachForwarder(_,Z,$)}detachForwarderFromAllPages(_){for(let[$,Z]of this.pageForwarders){let Q=Z.get(_);if(Q)Z.delete(_),$.off(_,Q);if(Z.size===0)this.pageForwarders.delete($)}}detachAllForwardersFromPage(_){let $=this.pageForwarders.get(_);if(!$)return;for(let[Z,Q]of $)_.off(Z,Q);this.pageForwarders.delete(_)}emit(_,...$){this.emitter.emitEvent(_,$,(Z)=>{if(C0.has(Z)&&!this.hasListeners(Z))this.detachForwarderFromAllPages(Z)})}async emitAsync(_,...$){await this.emitter.emitEventAsync(_,$,(Z)=>{if(C0.has(Z)&&!this.hasListeners(Z))this.detachForwarderFromAllPages(Z)})}hasPageWaiters(){return this.hasListeners("page")}unregisterPage(_){this.detachAllForwardersFromPage(_),this.openPages=this.openPages.filter(($)=>$!==_)}async newPage(){if(this.primaryDeferred){if(this.primaryDeferred=!1,this.attachAllForwardersToPage(this.primaryPage,!1),this.emit("page",this.primaryPage),this.hasPageWaiters())this.primaryPage.ensurePopupLoop();return this.primaryPage}let $=(await this.primaryPage.client.send(this.primaryPage.sessionId,"context_new_page")).data?.payload;if(!$?.session_id)throw Error("context_new_page did not return a child session_id");return await this.attachChildSession($.session_id,K1($.viewport),null,$.video_path??null)}pages(){return this.activePages()}hasServiceWorkerInterest(){return this.hasListeners("serviceworker")||this.knownServiceWorkers.size>0||this.serviceWorkersQueried}serviceWorkers(){if(this.serviceWorkersQueried=!0,!this.closed)this.syncServiceWorkers();return[...this.knownServiceWorkers.values()]}ensureServiceWorkerFeed(){this.serviceWorkerFeed.ensure(!0)}stopServiceWorkerFeed(){this.serviceWorkerFeed.stop()}async syncServiceWorkers(){if(this.closed||this.primaryPage.isClosed())return;let _=this.serviceWorkerFeed.client??this.primaryPage.client;try{let $=await _.send(this.primaryPage.sessionId,"list_service_workers");this.reconcileServiceWorkers($.data?.payload)}catch{}}flushServiceWorkers(){return this.serviceWorkerFeed.flush()}reconcileServiceWorkers(_){if(!Array.isArray(_))return;let $=new Set,Z=[];for(let Q of _){if(!Q||typeof Q.worker_id!=="string"||!Q.worker_id)continue;if($.add(Q.worker_id),!this.knownServiceWorkers.has(Q.worker_id)){let G=new P_(this.primaryPage.client,this.primaryPage.sessionId,Q.worker_id,typeof Q.url==="string"?Q.url:"",()=>this.defaultTimeoutOverride??C_);this.knownServiceWorkers.set(Q.worker_id,G),Z.push(G)}}for(let[Q,G]of[...this.knownServiceWorkers.entries()])if(!$.has(Q))this.knownServiceWorkers.delete(Q),G.markClosed();for(let Q of Z)this.emit("serviceworker",Q)}on(_,$){if(this.emitter.addEventListener(_,$,!1),_==="page")for(let Z of this.activePages())Z.ensurePopupLoop();else if(_==="serviceworker")this.ensureServiceWorkerFeed();else if(C0.has(_))for(let Z of this.activePages())this.attachForwarder(Z,_,!1);return this}once(_,$){if(this.emitter.addEventListener(_,$,!0),_==="page")for(let Z of this.activePages())Z.ensurePopupLoop();else if(_==="serviceworker")this.ensureServiceWorkerFeed();else if(C0.has(_))for(let Z of this.activePages())this.attachForwarder(Z,_,!1);return this}off(_,$){if(this.emitter.removeEventListener(_,$),_==="serviceworker"&&!this.hasListeners("serviceworker"))this.stopServiceWorkerFeed();if(C0.has(_)&&!this.hasListeners(_))this.detachForwarderFromAllPages(_);return this}addListener(_,$){return this.on(_,$)}removeListener(_,$){return this.off(_,$)}removeAllListeners(_){if(_===void 0){this.emitter.clearAll(),this.stopServiceWorkerFeed();for(let $ of C0)this.detachForwarderFromAllPages($)}else{if(this.emitter.removeAllEventListeners(_),_==="serviceworker")this.stopServiceWorkerFeed();if(C0.has(_))this.detachForwarderFromAllPages(_)}return this}async waitForEvent(_,$){let Z=typeof $==="function"?$:$?.predicate,G=(typeof $==="function"?void 0:$?.timeout)??this.defaultTimeoutOverride??C_;return await P0(new Promise((Y,J)=>{let X=!1,K=(L)=>{if(X)return;if(X=!0,W)clearTimeout(W);this.off(_,V),Y(L)},N=(L)=>{if(X)return;if(X=!0,W)clearTimeout(W);this.off(_,V),J(L)},V=(...L)=>{let T=L.length<=1?L[0]:L;if(!Z){K(T);return}Promise.resolve(Z(T)).then((B)=>{if(B)K(T)}).catch((B)=>N(B))},W=G===0?null:setTimeout(()=>{N(Error(`context.waitForEvent('${_}') timed out after ${G}ms`))},G);this.on(_,V)}))}normalizeCookies(_){if(!Array.isArray(_))return[];return _.map(($)=>{let Z=$;return{name:String(Z.name??""),value:String(Z.value??""),domain:String(Z.domain??""),path:String(Z.path??"/"),expires:typeof Z.expires==="number"?Z.expires:-1,httpOnly:!!Z.httpOnly,secure:!!Z.secure,sameSite:Z.sameSite==="Strict"||Z.sameSite==="Lax"||Z.sameSite==="None"?Z.sameSite:"Lax"}})}async cookies(_){let $=_===void 0?[]:Array.isArray(_)?_:[_],Z=await this.primaryPage.client.send(this.primaryPage.sessionId,"context_get_cookies",{urls:$});return this.normalizeCookies(Z.data?.payload)}async addCookies(_){await this.primaryPage.client.send(this.primaryPage.sessionId,"context_add_cookies",{cookies:_})}async clearCookies(){await this.primaryPage.client.send(this.primaryPage.sessionId,"context_clear_cookies")}async grantPermissions(_,$){await this.primaryPage.client.send(this.primaryPage.sessionId,"context_grant_permissions",{permissions:_,origin:$?.origin??null})}async clearPermissions(){await this.primaryPage.client.send(this.primaryPage.sessionId,"context_clear_permissions")}async setOffline(_){await this.primaryPage.client.send(this.primaryPage.sessionId,"context_set_offline",{offline:Boolean(_)})}async setGeolocation(_){await this.primaryPage.client.send(this.primaryPage.sessionId,"context_set_geolocation",{geolocation:_===null?null:{latitude:_.latitude,longitude:_.longitude,..._.accuracy!==void 0?{accuracy:_.accuracy}:{}}})}async setExtraHTTPHeaders(_){let $={..._};if(await this.primaryPage.client.send(this.primaryPage.sessionId,"context_set_extra_headers",{headers:$}),this.request instanceof n0)this.request.setExtraHTTPHeaders($)}async addInitScript(_,$){let Z=await f$(_,$);await this.primaryPage.client.send(this.primaryPage.sessionId,"context_add_init_script",{script:Z,page_only:!1})}hasExposedBinding(_){return this.contextBindings.has(_)}async exposeFunction(_,$){if(typeof $!=="function")throw Error("browserContext.exposeFunction: callback must be a function");await this.exposeBinding(_,(Z,...Q)=>$(...Q))}async exposeBinding(_,$,Z){if(!_||typeof _!=="string")throw Error("browserContext.exposeBinding: name must be a non-empty string");if(typeof $!=="function")throw Error("browserContext.exposeBinding: callback must be a function");if(this.contextBindings.has(_))throw Error(`Function "${_}" has been already registered`);for(let Y of this.openPages)if(!Y.isClosed()&&Y.hasExposedBinding(_))throw Error(`Function "${_}" has been already registered in one of the pages`);let Q=!!Z?.handle;this.contextBindings.set(_,{callback:$,needsHandle:Q});let G=[];try{for(let Y of this.openPages)if(!Y.isClosed())await Y.registerExposedBinding(_,$,Q,!0),G.push(Y)}catch(Y){this.contextBindings.delete(_);for(let J of G)J.unregisterExposedBindingLocal(_);throw Y}}async storageState(_){let Z=(await this.primaryPage.client.send(this.primaryPage.sessionId,"context_storage_state",{indexed_db:!!_?.indexedDB})).data?.payload??{},Q={cookies:this.normalizeCookies(Z.cookies),origins:Array.isArray(Z.origins)?Z.origins:[]};if(_?.path){await Z0.mkdir(T0.dirname(_.path),{recursive:!0}),await Z0.writeFile(_.path,JSON.stringify(Q,null,2),{mode:384});try{await Z0.chmod(_.path,384)}catch{}}return Q}async newCDPSession(_){if(!(_ instanceof t0)||!this.openPages.includes(_))throw Error("browserContext.newCDPSession: page must be a page of this context");if(_.isClosed())throw Error("browserContext.newCDPSession: the page has been closed");return j1.attach({client:_.client,socketPath:_.socketPath,sessionId:_.sessionId})}async close(){if(this.closed)return;let _=null;if(this.harRecorders.length>0){for(let Q of this.openPages)if(!Q.isClosed())await Q.flushNetworkNow().catch(()=>{return});let Z=this.harRecorders.splice(0);for(let Q of Z)try{await Q.flush()}catch(G){if(_===null)_=G}}for(let Z of this.openPages)if(!Z.isClosed())try{await Z.flushHarRecorders()}catch(Q){if(_===null)_=Q}this.closed=!0,this.tracingImpl?.dispose(),this.stopServiceWorkerFeed();for(let Z of this.knownServiceWorkers.values())Z.markClosed();this.knownServiceWorkers.clear();for(let Z of C0)this.detachForwarderFromAllPages(Z);this.contextWsRoutes=[];let $=this.openPages.filter((Z)=>Z!==this.primaryPage);for(let Z of $)await Z.close();if(await this.primaryPage.cleanup(),this.primaryPage.markClosed(),this.closeHook){let Z=this.closeHook;this.closeHook=null,await Z()}if(this.emit("close",this),this.emitter.clearAll(),_!==null)throw _}}function H6(_,$){try{return $(new URL(_))}catch{return!1}}x1(t0.prototype);J1(t0.prototype,"page",void 0,["refreshFramesAfterNavigation","runPopupLoop","ensureDialogLoop","runDialogLoop","ensureFileChooserLoop","runFileChooserLoop","syncWorkers","flushWorkers","readConsole","flushConsole","deliverConsole","readNetwork","flushNetwork","deliverNetwork","readFrameEvents","flushFrames","deliverFrames","syncTelemetryWatermark","runRouteLoop","syncFetchPatterns","ensureWsRouteInstalled","waitDialogReady","flushNetworkNow","flushHarRecorders","cleanup","finalizeVideo","videoHandle","captureTraceScreenshot","captureTraceHtml","flushTelemetryForTrace"]);J1(p1.prototype,"browserContext",void 0,["attachChildSession","syncPageRoutes","hasServiceWorkerInterest","syncServiceWorkers","flushServiceWorkers","videos","startHarRecording","isTracingActive"]);J1(w_.prototype,"video",void 0,["markFinalized","markFailed","isFinalized"]);var O6=60000;function p(_){process.stdout.write(`__PR_EVENT__:${JSON.stringify(_)}
`)}function I6(_){if(!_)return{};return{viewport:{width:_.width,height:_.height},colorScheme:_.theme,engine:_.engine,isMobile:_.isMobile,hasTouch:_.hasTouch,deviceScaleFactor:_.deviceScaleFactor}}function q6(_){let $=q.join(q.dirname(_.absFile),_.snapshotDir,q.basename(_.absFile)),Z=_.segments.flatMap((V)=>V.split(/[/\\]+/)).filter((V)=>Boolean(V)&&V!=="."&&V!=="..");if(Z.length===0)return $;let Q=d0(_.projectName).replace(/^-+|-+$/g,"")||"matrix",G=Z.slice(0,-1).map((V)=>d0(V).replace(/^-+|-+$/g,"")).filter(Boolean),Y=Z[Z.length-1],J=q.extname(Y),X=/^\.[a-zA-Z0-9]+$/.test(J)?J:"",K=X?Y.slice(0,-X.length):Y,N=d0(K).replace(/^-+|-+$/g,"")||"snapshot";return q.join($,...G,`${Q}-${N}${X}`)}function F6(_){let $=q.relative(_.testDir,_.absFile),Z=q.dirname($),Q=q.basename(_.absFile),G=_.projectName?d0(_.projectName):"",Y=d0(_.titlePath.join("-")),J=_.segments.flatMap((W)=>W.split(/[/\\]+/)).filter(Boolean),X="",K="";if(J.length>0){let W=J[J.length-1];K=q.extname(W);let L=K?W.slice(0,-K.length):W;X=[...J.slice(0,-1),L].map(d0).join(q.sep)}let N={snapshotDir:_.snapshotDir,testDir:_.testDir,platform:process.platform,snapshotSuffix:process.platform,projectName:G,testName:Y,testFilePath:$,testFileDir:Z,testFileName:Q,arg:X,ext:K},V=_.template.replace(/\{(-?)(snapshotDir|testDir|platform|snapshotSuffix|projectName|testName|testFilePath|testFileDir|testFileName|arg|ext)\}/g,(W,L,T)=>{let B=N[T]??"";if(L)return B?`-${B}`:"";return B});return q.resolve(_.testDir,V)}async function a1(_,$){if(_===void 0||_===null)return;if(typeof _==="string")return JSON.parse(await Q0.readFile(q.resolve($,_),"utf8"));return _}function u$(_){if(!_)return{mode:"off"};if(typeof _==="string"){let $=_;if($==="off"||$==="on"||$==="retain-on-failure"||$==="on-first-retry"||$==="on-all-retries")return{mode:$};return{mode:"off"}}if(typeof _==="object"&&"mode"in _&&typeof _.mode==="string")return{mode:_.mode,size:_.size};return{mode:"off"}}function c$(_,$){switch(_){case"on":case"retain-on-failure":return!0;case"on-first-retry":return $===1;case"on-all-retries":return $>=1;case"off":default:return!1}}function n$(_){let $={screenshots:!0,snapshots:!0,sources:!0,attachments:!0};if(!_)return{mode:"off",...$};let Z=(Q)=>Q==="off"||Q==="on"||Q==="retain-on-failure"||Q==="on-first-retry"||Q==="on-all-retries"||Q==="retain-on-first-failure";if(typeof _==="string")return{mode:Z(_)?_:"off",...$};if(typeof _==="object"&&"mode"in _&&typeof _.mode==="string")return{mode:Z(_.mode)?_.mode:"off",screenshots:_.screenshots??!0,snapshots:_.snapshots??!0,sources:_.sources??!0,attachments:_.attachments??!0};return{mode:"off",...$}}function d$(_,$){switch(_){case"on":case"retain-on-failure":return!0;case"retain-on-first-failure":return $===0;case"on-first-retry":return $===1;case"on-all-retries":return $>=1;case"off":default:return!1}}function l$(_,$,Z){switch(_){case"on":return!0;case"on-first-retry":return $===1;case"on-all-retries":return $>=1;case"retain-on-failure":return Z;case"retain-on-first-failure":return $===0&&Z;case"off":default:return!1}}async function K2(_,$,Z,Q,G,Y){let J=_.send("default","lease_test_context",{engine:Z,viewport:Q.viewport?{width:Q.viewport.width,height:Q.viewport.height,device_scale_factor:Q.deviceScaleFactor??1}:void 0,color_scheme:Q.colorScheme,locale:Q.locale,timezone_id:Q.timezoneId,extra_headers:Q.extraHTTPHeaders??{},as_profile:Q.as,ignore_https_errors:!!Q.ignoreHTTPSErrors,offline:!!Q.offline,geolocation:Q.geolocation??void 0,user_agent:Q.userAgent,is_mobile:!!Q.isMobile,has_touch:!!Q.hasTouch,http_credentials:Q.httpCredentials??void 0,javascript_enabled:Q.javaScriptEnabled??!0,record_video:Y?{dir:q.resolve(Y.dir),...Y.size?{size:Y.size}:{}}:void 0},{privileged:!0}),X=!1,K;try{K=await P0(J)}catch(T){throw X=!0,J.then(async(B)=>{if(!X)return;let z=B.data?.payload?.session_id;if(z)await _.send(z,"release_test_context",{},{privileged:!0})}).catch(()=>{return}),T}let N=K.data?.payload,V=N.session_id,W=new t0(_,$,V,{baseURL:Q.baseURL,viewport:K1(N.viewport),actionTimeout:Q.actionTimeout,navigationTimeout:Q.navigationTimeout,settleMode:Q.settleMode,videoPath:N.video_path??null,slowMo:Q.launchOptions?.slowMo}),L=new p1(W);if(L.engineName=Z,L.request=new n0({baseURL:Q.baseURL,extraHTTPHeaders:Q.extraHTTPHeaders,ignoreHTTPSErrors:Q.ignoreHTTPSErrors,cookies:l1(L)}),Q.recordHar)L.startHarRecording(Q.recordHar,G);try{let T=await a1(Q.storageState,G);if(Array.isArray(T?.cookies)&&T.cookies.length>0)await L.addCookies(T.cookies);if(Array.isArray(T?.origins)&&T.origins.length>0){let B=T.origins.filter((z)=>{if(!z||typeof z.origin!=="string")return!1;let M=Array.isArray(z.localStorage)&&z.localStorage.length>0,H=Array.isArray(z.indexedDB)&&z.indexedDB.length>0;return M||H}).map((z)=>({origin:z.origin,localStorage:Array.isArray(z.localStorage)?z.localStorage:[],...Array.isArray(z.indexedDB)&&z.indexedDB.length>0?{indexedDB:z.indexedDB}:{}}));if(B.length>0)await _.send(V,"context_seed_storage_origins",{origins:B})}}catch(T){try{await L.close(),await _.send(V,"release_test_context",{},{privileged:!0})}catch{}throw T}return{sessionId:V,page:W,context:L}}function E_(_){let $=null,Z={newContext:async(Q={})=>{if(_.ensureWarmed)await _.ensureWarmed();let G={..._.baseUse()};if(!("recordHar"in Q))delete G.recordHar;for(let[X,K]of Object.entries(Q))if(X!=="recordVideo")G[X]=K;let Y=await K2(_.client,_.socketPath,_.engine,G,_.configDir,Q.recordVideo);Y.context.deferPrimaryPage(),Y.context.onClose(async()=>{try{let X=await _.client.send(Y.sessionId,"release_test_context",{},{privileged:!0});if(Array.isArray(X.visited_routes)&&X.visited_routes.length>0)_.onVisitedRoutes?.(X.visited_routes)}catch{}});let J=_.autoTrace?.();if(J?.enabled)await Y.context.tracing.start({title:J.title,screenshots:J.screenshots,snapshots:J.snapshots,sources:J.sources}),_.extraTracedContexts?.push(Y.context);return _.extraContexts.push(Y.context),Y.context},newPage:async(Q)=>(await Z.newContext(Q)).newPage(),contexts:()=>{let Q=_.mainContext();return[...Q?[Q]:[],..._.extraContexts].filter((G)=>!G.isClosed())},browserType:()=>({name:()=>_.engine}),version:()=>"",isConnected:()=>!0,newBrowserCDPSession:async()=>{if(_.ensureWarmed)await _.ensureWarmed();let Q=await C1.attach({client:_.client,socketPath:_.socketPath,engine:_.engine});return _.browserCdpSessions?.push(Q),Q},startTracing:async(Q,G)=>{if(_.ensureWarmed)await _.ensureWarmed();let Y=G;if(Y===void 0&&Q!==void 0&&typeof Q==="object"&&Q!==null&&!("goto"in Q))Y=Q;if(await _.client.send("default","browser_start_tracing",{engine:_.engine,screenshots:!!Y?.screenshots,...Y?.categories?{categories:Y.categories}:{}}),$=Y?.path??null,_.browserTracingState)_.browserTracingState.active=!0},stopTracing:async()=>{let Q=$;if($=null,_.browserTracingState)_.browserTracingState.active=!1;let Y=(await _.client.send("default","browser_stop_tracing",{engine:_.engine})).data?.payload?.base64;if(typeof Y!=="string")throw Error("browser.stopTracing: playrightd returned no trace payload");let J=Buffer.from(Y,"base64");if(Q){let X=q.resolve(Q),K=q.dirname(X);await Q0.mkdir(K,{recursive:!0});let N=q.join(K,`${q.basename(X)}.playright-${process.pid}-${y_()}.tmp`);try{await Q0.writeFile(N,J),await Q0.rename(N,X)}catch(V){throw await Q0.unlink(N).catch(()=>{return}),V}}return J}};return Z}async function b_(_){for(let $ of _)try{await $.close()}catch{}}function p$(_){return _.join("-").toLowerCase().replace(/[^a-z0-9]+/g,"-").replace(/^-|-$/g,"").slice(0,80)}async function i$(_,$,Z){if(!_.retentionDir)return await Q0.writeFile($,Z),$;let Q=await Q0.open($,"wx",384).catch((G)=>{if(G.code!=="EEXIST")throw G;return $+=`-${y_()}`,Q0.open($,"wx",384)});try{await Q.writeFile(Z);let G=await Q.stat({bigint:!0}),Y=await Q0.realpath($),J=D6("sha256").update(Y).digest("hex"),X=`{"path":${JSON.stringify(Y)},"kind":"results","pid":${process.pid},"dev":${G.dev},"ino":${G.ino},"ctime":${G.ctimeNs/1000000000n},"ctime_ns":${G.ctimeNs%1000000000n}}`,K=q.join(_.retentionDir,`${J}.${y_()}.new`);return await Q0.writeFile(K,X,{flag:"wx",mode:384}),await Q0.rename(K,q.join(_.retentionDir,`${J}.json`)),$}finally{await Q.close()}}function U6(_,$){if(!(_ instanceof Error))return;let Z=_[Z2];return s$(_.stack,$)??(typeof Z==="string"?s$(Z,$):void 0)}function s$(_,$){if(!_)return;let Z=$.replace(/\\/g,"/");for(let Q of _.split(`
`)){let G=Q.replace(/\\/g,"/"),Y=G.indexOf(Z);if(Y<0)continue;let J=G.slice(Y+Z.length).match(/^(?:\?[^:)]*)?:(\d+)(?::(\d+))?/);if(J)return`${$}:${J[1]}${J[2]?`:${J[2]}`:""}`}return}var e0=["baseURL","storageState","extraHTTPHeaders","ignoreHTTPSErrors","viewport","deviceScaleFactor","locale","timezoneId","colorScheme","offline","geolocation","userAgent","isMobile","hasTouch","httpCredentials","javaScriptEnabled","recordHar","trace","video","mock"];class W2{scopeKey="";entries=new Map;order=[];async ensureScope(_,$){if(this.scopeKey===_)return[];let Z=await this.teardownAll();if($)await $();return this.scopeKey=_,Z}async resolveLayer(_,$,Z,Q,G){let Y=this.entries.get(_);if(Y)return Y.value;let J,X,K=new Promise((H,R)=>{J=H,X=R}),N,V=new Promise((H)=>{N=H}),W=!1,L=null,T=!1,B=Promise.resolve().then(()=>Z(Q,async(H)=>{W=!0,J(H),await V},G)).then(()=>{if(!W)X(Error(`Fixture "${$}" finished without calling use().`))},(H)=>{if(!W)X(H);else L=H,T=!0});B.catch(()=>{});let z=await K,M={key:_,name:$,value:z,teardown:async()=>{if(N(),await B,T)throw L}};return this.entries.set(_,M),this.order.push(M),z}async teardownAll(){let _=[],$=this.order.splice(0).reverse();this.entries.clear();for(let Z of $)try{await Z.teardown()}catch(Q){_.push(Q)}return _}}var j6=new Set(["page","context","request"]);function f_(_,$,Z=new Set){if(Z.has(_))return!1;let Q=$[_];if(!Q||Q.isOption)return!1;Z.add(_);try{let G=[];for(let Y=Q;Y;Y=Y.parent){if(Y.isOption)break;if(Y.fn)G.push(Y)}if(G.length===0)return!1;for(let Y of G){if(Y.scope!=="worker")return!1;if(Y.deps===null)return!1;for(let J of Y.deps){if(J===_)continue;if(j6.has(J))return!1;let X=$[J];if(X&&!X.isOption&&!f_(J,$,Z))return!1}}return!0}finally{Z.delete(_)}}function C6(_){let $=_.customFixtures,Z=Object.keys($).filter((M)=>!$[M].isOption),Q=new Set,G=!1;for(let M of[_.fn,..._.beforeEachHooks,..._.afterEachHooks,...(_.skipConditions??[]).map((H)=>H.fn),...(_.failConditions??[]).map((H)=>H.fn)]){let H=h_(M);if(H===null)G=!0;else for(let R of H)Q.add(R)}for(let M of Z)if($[M].auto)Q.add(M);let Y={page:["context",...e0],context:e0,browser:e0,request:e0},J=new Set,X=G?[...Z,...Q]:[...Q];while(X.length>0){let M=X.pop();if(J.has(M))continue;J.add(M);let H=Y[M];if(H){for(let C of H)if(!Q.has(C))Q.add(C),X.push(C)}let R=$[M];if(R&&!R.isOption)for(let C=R;C;C=C.parent){if(C.isOption)break;if(C.deps===null)G=!0;else for(let f of C.deps)if(f!==M&&!Q.has(f))Q.add(f),X.push(f)}}let K=G||Q.has("page")||Q.has("context"),N=G||Q.has("browser"),V=G||Q.has("request");if(K||N||V)for(let M of e0)Q.add(M);let W=G?Z:Z.filter((M)=>Q.has(M)),L=[],T=new Set,B=(M)=>{if(T.has(M)||!$[M]||$[M].isOption)return;T.add(M);for(let H=$[M];H;H=H.parent){if(H.isOption)break;for(let R of H.deps??Z)if(R!==M)B(R)}L.push(M)};for(let M of e0)if(W.includes(M))B(M);let z=L.length;for(let M of W)B(M);return{ordered:L,optionPrefix:z,needsBrowserContext:K,needsBrowser:N,needsRequest:V}}function o$(_){let $=`Test timeout of ${_}ms exceeded.`,Z=G2();if(!Z)return new r1($);let Q=new r1(`${Z.name}: ${$}${Z.locator?`
Call log:
  - waiting for ${Z.locator}`:""}`),G=Z.stack.split(`
`).slice(1).join(`
`);if(G)Q.stack=`${Q.name}: ${Q.message}
${G}`;let Y=X2();if(Y&&Z.locator)Y.lastFailedLocator=Z.locator;return Q}async function P6(_,$,Z,Q,G,Y,J,X,K,N){let{ordered:V,optionPrefix:W}=$,L=Z.__createBrowserFixtures,T={...Z};delete T.__createBrowserFixtures;for(let[O,E]of Object.entries(_.customFixtures))for(let x=E;x;x=x.parent)if(x.isOption){T[O]=O in N?N[O]:x.optionDefault;break}let B=!1,z=(O)=>new Promise((E)=>setTimeout(E,O)),M=0,H=null,R=null,C=null,f=new Promise((O,E)=>{C=E});f.catch(()=>{});let c=()=>{if(R)clearTimeout(R),R=null},l=Date.now(),A0=(O,E=!1)=>{c(),Q.timeout=O;let x=O>0&&Number.isFinite(O)?Math.round(O):0;if(p({type:"test_timeout",timeoutMs:x,...E?{resetClock:!0,retry:Q.retry}:{}}),O>0&&Number.isFinite(O)){let F=Math.max(0,l+O-Date.now());s1(l+O),R=setTimeout(()=>{let A=o$(O);B=!0,p({type:"test_teardown",timedOut:!0}),K(A),C?.(A)},F)}else s1(null)},W0=globalThis;W0.__playrightSetActiveTestTimeout=(O)=>A0(O,!1),W0.__playrightActiveTestInfo=Q,A0(X,!0);let t=[],S=(O)=>{let E=[];for(let A=_.customFixtures[O];A;A=A.parent){if(A.isOption)break;if(A.fn)E.unshift(A)}let x=f_(O,_.customFixtures),F=O;for(let A of E)if(x)F=`${F}:${(A.origin??A).id}`,t.push({name:O,def:A,workerKey:F});else t.push({name:O,def:A})};if(V.slice(0,W).forEach(S),L&&($.needsBrowserContext||$.needsRequest||$.needsBrowser))t.push({name:"__browser",def:{fn:async(O,E)=>{let x=await L(O);Object.assign(T,x),await E(void 0)}}});V.slice(W).forEach(S);let k=!1,h=()=>{if(k)return;k=!0,S_()},g=async()=>{if(B){h();return}if(M<t.length){let{name:F,def:A,workerKey:D}=t[M++];if(D){try{let j={...T,...J},e=await Y.resolveLayer(D,F,A.fn,j,G);T[F]=e}catch(j){if(H===null)H=j;return}await g();return}let P=!1;try{await A.fn(T,async(j)=>{P=!0,T[F]=j,await g()},Q)}catch(j){if(H===null)H=j}if(!P&&H===null)H=Error(`Fixture "${F}" finished without calling use().`);if(!P&&B)h();return}let O=!1,E=Boolean(_.expectedFail);if(globalThis.__playrightActiveTestExpectedFail=null,E)Q.expectedStatus="failed",Q.annotations.push({type:"fail"});let x=(async()=>{for(let F of _.skipConditions??[])if(F.fn(T))throw O=!0,Q.annotations.push({type:F.fixme?"fixme":"skip",...F.reason?{description:F.reason}:{}}),Error(`__PR_SKIP__:${F.reason??""}`);for(let F of _.failConditions??[])if(F.fn(T))E=!0,Q.expectedStatus="failed",Q.annotations.push({type:"fail",...F.reason?{description:F.reason}:{}});for(let F of _.beforeEachHooks)await F(T,Q);await _.fn(T,Q)})();x.catch(()=>{});try{await Promise.race([x,f])}catch(F){if(H===null)H=F}finally{if(B)if(await Promise.race([x.then(()=>!0,()=>!0),z(250).then(()=>!1)]))S_();else x_();let F=E||Boolean(globalThis.__playrightActiveTestExpectedFail);globalThis.__playrightActiveTestExpectedFail=null;let A=H instanceof Error&&H.message.startsWith("__PR_SKIP__:"),D=globalThis.__playrightExpectContext,P=Boolean(D?.softErrors&&D.softErrors.length>0);if(F&&!A&&!B){if(H===null&&!P)H=Error("Expected to fail, but passed.");else if(H=null,D?.softErrors)D.softErrors.length=0}if(Q.status=B?"timedOut":H===null?"passed":A?"skipped":"failed",!O)for(let j of _.afterEachHooks)try{await j(T,Q)}catch(e){if(H===null)H=e}}},a=Q2(()=>g());try{let O=f.then(()=>!1,()=>!0);if(await Promise.race([a.then(()=>!1),O])){if(H===null)H=o$(Q.timeout);let x=Math.min(Math.max(Q.timeout,1000),1e4);if(!await Promise.race([a.then(()=>!0),z(x).then(()=>!1)]))console.error(`[playright] teardown of "${_.title}" did not finish within ${x}ms after its timeout`),K(W1(H)?H:new r1("Teardown abandoned."))}}finally{if(c(),s1(null),!B)p({type:"test_teardown"});x_(),delete W0.__playrightSetActiveTestTimeout,delete W0.__playrightActiveTestInfo}if(H!==null)throw H}async function w6(_,$){let Z=async(J)=>{let X=await import(t1(q.resolve(J)).href),K=X.default??X;if(typeof K!=="function")throw Error(`${J} must export a default function`);return K},Q={...process.env},G;if(_.setup)G=await(await Z(_.setup))($);let Y={};for(let[J,X]of Object.entries(process.env))if(X!==void 0&&Q[J]!==X)Y[J]=X;if(process.stdout.write(`
__PR_GLOBAL_READY__:${JSON.stringify({env:Y})}
`),await new Promise((J)=>{process.stdin.once("data",()=>J()),process.stdin.once("end",()=>J()),process.stdin.resume()}),typeof G==="function")await G();if(_.teardown)await(await Z(_.teardown))($)}function a$(_){if(!_)return[];if(typeof _==="string")return[new RegExp(_)];return Array.isArray(_)?_:[_]}function N2(_,$,Z,Q,G){let Y=_.matrixCell?.baseProject??_.projectName,J=Y?$.projects?.find((B)=>B.name===Y):void 0,X=_.grep?[new RegExp(_.grep)]:a$(J?.grep??$.grep),K=_.grepInvert?[new RegExp(_.grepInvert)]:a$(J?.grepInvert??$.grepInvert),N=_.lineFilters?.[Q]??_.lineFilters?.[G]??_.lineFilter,V=Z.tests.some((B)=>B.only),W=(_.excludeTests??[]).filter((B)=>B.file===Q),L=_.includeTests&&_.includeTests.length>0?_.includeTests:null,T=_.onlyTestIds&&_.onlyTestIds.length>0?new Set(_.onlyTestIds):null;return Z.tests.filter((B)=>{if(V&&!B.only)return!1;if(T&&!T.has(B.id))return!1;if(W.some((M)=>M.line===B.line&&M.titlePath.length===B.titlePath.length&&M.titlePath.every((H,R)=>H===B.titlePath[R])))return!1;if(L&&!L.some((M)=>q.resolve(M.file)===Q&&M.titlePath.length===B.titlePath.length&&M.titlePath.every((H,R)=>H===B.titlePath[R])))return!1;let z=B.titlePath.join(" ");if(X.length>0&&!X.some((M)=>M.test(z)))return!1;if(K.length>0&&K.some((M)=>M.test(z)))return!1;if(typeof N==="number"&&Math.abs(B.line-N)>3)return!1;return!0})}async function E6(_,$){process.on("unhandledRejection",()=>{});let Z={},Q=[],G=[],Y=_.matrixCell?.baseProject??_.projectName,X=(Y?$.projects?.find((V)=>V.name===Y):void 0)?.fullyParallel??$.fullyParallel??!1,K=0;for(let V of _.specFiles){let W=q.resolve(V),L=g_(W);try{await import(`${t1(W).href}?t=${Date.now()}`);let T=N2(_,$,L,W,V);if(Z[V]=T.length,_.listOnly)for(let B of T)Q.push({file:W,line:B.line,title:B.title,titlePath:B.titlePath,projectName:_.projectName??""});if(_.collectUnits){if((_.forbidOnly||$.forbidOnly)&&(L.hasOnly||L.tests.some((B)=>B.only)))G.push({file:V,testIds:[]});else if(T.length>0){let B=new Map;for(let z of T)if(z.serialScopeId===void 0&&(z.mode==="parallel"||z.mode===void 0&&X))G.push({file:V,testIds:[z.id]});else{let H=z.serialScopeId??z.modeScopeId??1,R=B.get(H);if(!R)R={file:V,testIds:[]},B.set(H,R),G.push(R);R.testIds.push(z.id)}}}}catch(T){if(_.listOnly){let B=T instanceof Error?T.stack??T.message:String(T);process.stderr.write(`Error loading ${V}:
${B}
`),K++}if(Z[V]=1,_.collectUnits)G.push({file:V,testIds:[]})}}if(_.listOnly&&K>0)throw Error(`${K} test file(s) failed to load`);let N=(V)=>new Promise((W,L)=>{process.stdout.write(V,(T)=>T?L(T):W())});if(_.listOnly)await N(`
__PR_COLLECT_TESTS__:${JSON.stringify(Q)}
`);if(_.collectUnits)await N(`
__PR_COLLECT_UNITS__:${JSON.stringify(G)}
`);await N(`
__PR_COLLECT__:${JSON.stringify(Z)}
`)}function O1(_,$){if(_===void 0)return $;let Z=$.replace(/:\d+$/,":0");if(!_.startsWith(Z))return _;let Q=_.slice(Z.length);return!Q||/^[/?#]/.test(Q)?$+Q:_}function S6(_){return{persistent:_,socketPath:null,client:null,warmedEngines:new Set,warnedWebkitLocale:!1,configCache:new Map,suiteCache:new Map,workerFixtures:new W2,workerContexts:[],workerRequestContexts:[],workerCdpSessions:[]}}async function x6(_,$){if(_.client&&_.socketPath===$)return await _.client.connect(),_.client;_.client?.close();let Z=new u($);return await Z.connect(),_.client=Z,_.socketPath=$,Z}async function V2(_){for(let $ of _.workerCdpSessions.splice(0))await $.detach().catch(()=>{return});await b_(_.workerContexts.splice(0));for(let $ of _.workerRequestContexts.splice(0))await $.dispose().catch(()=>{return})}async function r$(_){let $=await _.workerFixtures.teardownAll();return await V2(_),$}async function i1(_,$,Z,Q){if(_.warmedEngines.has(Z))return;let G=Math.max(Q,O6);p({type:"test_timeout",timeoutMs:G,resetClock:!0});let Y=new u($);try{let J=await e_(Y,Z,G);if(J==="ready")_.warmedEngines.add(Z);else if(J==="stalled")console.error(`[playright] the daemon did not answer the ${Z} warm-up within ${G}ms`)}finally{Y.close()}p({type:"test_timeout",timeoutMs:0})}async function L2(_,$){if(process.env.TEST_WORKER_INDEX=String(_.workerIndex??0),process.env.TEST_PARALLEL_INDEX=String(_.parallelIndex??0),_.matrixCell)process.env.PLAYRIGHT_MATRIX_CELL=_.matrixCell.id,process.env.PLAYRIGHT_MATRIX_VIEWPORT=_.matrixCell.viewport,process.env.PLAYRIGHT_MATRIX_THEME=_.matrixCell.theme,process.env.PLAYRIGHT_MATRIX_ENGINE=_.matrixCell.engine;else if($.persistent)delete process.env.PLAYRIGHT_MATRIX_CELL,delete process.env.PLAYRIGHT_MATRIX_VIEWPORT,delete process.env.PLAYRIGHT_MATRIX_THEME,delete process.env.PLAYRIGHT_MATRIX_ENGINE;let Z=I6(_.matrixCell),Q={};if(_.configPath){let W=$.persistent?$.configCache.get(_.configPath):void 0;if(W)Q={...W};else{let L=await import(t1(_.configPath).href),T=L.default??L;if($.persistent)$.configCache.set(_.configPath,T);Q={...T}}}if(_.metadata)Q={...Q,metadata:{...Q.metadata??{},..._.metadata}};else if(Q.metadata===void 0)Q={...Q,metadata:{}};let G=_.webServerOrigins,Y=G?.length===1?G[0]:null;if(G?.some(Boolean)&&Q.webServer){let L=(Array.isArray(Q.webServer)?Q.webServer:[Q.webServer]).map((T,B)=>{let z=G[B];return z?{...T,url:O1(T.url,z)}:T});Q={...Q,webServer:Array.isArray(Q.webServer)?L:L[0]}}if(Y){if(Q={...Q,use:{...Q.use,baseURL:O1(Q.use?.baseURL,Y)},projects:Q.projects?.map((W)=>W.use?.baseURL?{...W,use:{...W.use,baseURL:O1(W.use.baseURL,Y)}}:W)},_.projectUse?.baseURL)_.projectUse.baseURL=O1(_.projectUse.baseURL,Y)}else if(!Q.use?.baseURL&&Q.webServer&&!Array.isArray(Q.webServer)){let W=Q.webServer.port;if(typeof W==="number"&&W>0)Q={...Q,use:{...Q.use,baseURL:`http://localhost:${W}`}}}if(_.globalHooks){await w6(_.globalHooks,Q);return}if(_.collectOnly){await E6(_,Q);return}let J=`${_.configPath??""}::${_.projectName??""}::${_.engineOverride??""}::${_.matrixCell?.id??""}`,K=[...await $.workerFixtures.ensureScope(J,()=>V2($))],N=await x6($,_.socketPath),V=[];for(let W of _.specFiles){let L=q.resolve(W),T,B=$.persistent?$.suiteCache.get(L):void 0;if(B)T=B;else{T=g_(L);try{await import(`${t1(L).href}?t=${Date.now()}`)}catch(z){let M=_.engineOverride??_.matrixCell?.engine??_.projectUse?.engine??Q.use?.engine??"chromium";p({type:"test_result",file:L,line:0,title:`${q.relative(process.cwd(),L)}: failed to load`,titlePath:[],projectName:_.projectName??M,engine:M,status:"failed",durationMs:0,errorMessage:z instanceof Error?z.stack??z.message:String(z),telemetryEvents:[]}),p({type:"file_done",file:W});continue}if((_.forbidOnly||Q.forbidOnly)&&(T.hasOnly||T.tests.some((z)=>z.only)))throw Error(`forbidOnly is enabled in configuration, but test.only / describe.only was found in ${L}`);if($.persistent)$.suiteCache.set(L,T)}V.push({absFile:L,rawFile:W,reg:T}),p({type:"file_loaded",file:W})}for(let{absFile:W,rawFile:L,reg:T}of V){let B=N2(_,Q,T,W,L);if(B.length===0){p({type:"file_done",file:L});continue}let z={...Q.use??{},..._.projectUse??{},...Z},M=_.configPath?q.dirname(_.configPath):process.cwd(),H=_.engineOverride??z.engine??"chromium",R=[],C=async(A={})=>{let D=new o1,P=await a1("storageState"in A?A.storageState:z.storageState,M);D.add(P?.cookies);let j=new n0({baseURL:"baseURL"in A?A.baseURL:z.baseURL,extraHTTPHeaders:"extraHTTPHeaders"in A?A.extraHTTPHeaders:z.extraHTTPHeaders,ignoreHTTPSErrors:"ignoreHTTPSErrors"in A?A.ignoreHTTPSErrors:z.ignoreHTTPSErrors,cookies:R1(D),timeout:A.timeout});return R.push(j),j},f=async(A={})=>{let D=new o1,P=await a1("storageState"in A?A.storageState:z.storageState,M);D.add(P?.cookies);let j=new n0({baseURL:"baseURL"in A?A.baseURL:z.baseURL,extraHTTPHeaders:"extraHTTPHeaders"in A?A.extraHTTPHeaders:z.extraHTTPHeaders,ignoreHTTPSErrors:"ignoreHTTPSErrors"in A?A.ignoreHTTPSErrors:z.ignoreHTTPSErrors,cookies:R1(D),timeout:A.timeout});return $.workerRequestContexts.push(j),j},c=[],l=E_({client:N,socketPath:_.socketPath,engine:H,configDir:M,baseUse:()=>z,mainContext:()=>null,extraContexts:c,ensureWarmed:()=>i1($,_.socketPath,H,_.timeoutMs??Q.timeout??30000)}),W0={browser:E_({client:N,socketPath:_.socketPath,engine:H,configDir:M,baseUse:()=>z,mainContext:()=>null,extraContexts:$.workerContexts,browserCdpSessions:$.workerCdpSessions,ensureWarmed:()=>i1($,_.socketPath,H,_.timeoutMs??Q.timeout??30000)}),playwright:{request:{newContext:f},selectors:k0}},t=null,S={browser:l,playwright:{request:{newContext:C},selectors:k0},browserName:H,baseURL:z.baseURL,storageState:z.storageState,extraHTTPHeaders:z.extraHTTPHeaders,ignoreHTTPSErrors:z.ignoreHTTPSErrors,viewport:z.viewport,deviceScaleFactor:z.deviceScaleFactor,locale:z.locale,timezoneId:z.timezoneId,colorScheme:z.colorScheme,offline:z.offline,geolocation:z.geolocation,userAgent:z.userAgent,isMobile:z.isMobile,hasTouch:z.hasTouch,httpCredentials:z.httpCredentials,recordHar:z.recordHar},k={project:{name:_.projectName??"",use:{...z}},..._.matrixCell?{matrixCell:{..._.matrixCell}}:{},workerIndex:_.workerIndex??0,parallelIndex:_.parallelIndex??0,config:Q},h=[],g=new Map,a=new Map,O=async(A,D,P,j)=>{let e=P>0&&Number.isFinite(P);if(e)p({type:"test_timeout",timeoutMs:P,resetClock:!0});let y0;try{let V0=(async()=>{let _0=h_(A),N0={...S},I0=[],E0=_0===null||_0.includes("request");if(j&&Object.keys(j).length>0){for(let[y,i]of Object.entries(j))if(i.isOption)N0[y]=y in z?z[y]:i.optionDefault;let Y0=Object.keys(j).filter((y)=>!j[y].isOption),o=_0===null?Y0:Y0.filter((y)=>_0.includes(y)),b0=[],h0=new Set,S0=(y)=>{if(h0.has(y)||!j[y]||j[y].isOption)return;h0.add(y);for(let i=j[y];i;i=i.parent){if(i.isOption)break;let q0=i.deps??Y0;if(i.deps===null||q0.includes("request"))E0=!0;for(let m of q0)if(m!==y)S0(m)}b0.push(y)};for(let y of o)S0(y);for(let y of b0){let i=[];for(let J0=j[y];J0;J0=J0.parent)i.push(J0);i.reverse();let q0=f_(y,j),m=y;for(let J0 of i)if(J0.isOption)N0[y]=y in z?z[y]:J0.optionDefault;else if(J0.fn)if(q0)m=`${m}:${(J0.origin??J0).id}`,I0.push({name:y,fn:J0.fn,workerKey:m});else I0.push({name:y,fn:J0.fn})}}if(!t&&E0)t=await C();N0.request=t??void 0;let b=I1(),G0=z.testIdAttribute;if(G0)k0.setTestIdAttribute(G0);let B0=async(Y0)=>{if(Y0>=I0.length){await A(N0,k);return}let{name:o,fn:b0,workerKey:h0}=I0[Y0];if(h0){let q0={...N0,...W0};N0[o]=await $.workerFixtures.resolveLayer(h0,o,b0,q0,k),await B0(Y0+1);return}let S0=!1,y=null,i=!1;if(await b0(N0,async(q0)=>{S0=!0,N0[o]=q0;try{await B0(Y0+1)}catch(m){y=m,i=!0}},k),!S0)await B0(Y0+1);if(i)throw y};try{await B0(0)}finally{if(G0&&I1()===G0)k0.setTestIdAttribute(b)}})();if(!e)return await V0;V0.catch(()=>{});let O0=new Promise((_0,N0)=>{y0=setTimeout(()=>N0(Error(`Test timeout of ${P}ms exceeded while running "${D}" hook.`)),P)});await Promise.race([V0,O0])}finally{if(y0)clearTimeout(y0);if(e)p({type:"test_timeout",timeoutMs:0})}},E=async(A,D)=>{while(h.length>A){let P=h.pop(),j=g.get(P.id);g.delete(P.id);let e=a.has(P.id);for(let y0 of P.afterAllHooks)try{await O(y0,"afterAll",D,j)}catch(V0){if(!e)K.push(V0)}}},x=new Set,F=I1();try{for(let A of B){let D={...Q.use??{},..._.projectUse??{},...A.useOptions,...Z};if(Y&&D.baseURL)D.baseURL=O1(D.baseURL,Y);let P=_.engineOverride??_.matrixCell?.engine??D.engine??"chromium",j=_.projectName??P;if(A.skip||A.serialScopeId!==void 0&&x.has(A.serialScopeId)){p({type:"test_result",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,status:"skipped",durationMs:0,telemetryEvents:[]});continue}let e=(A.timeoutMs??_.timeoutMs??Q.timeout??30000)*(A.slow?3:1),y0=1+(A.retries??_.retries??Q.retries??0),V0=(_.resumeAttempts??[]).find((b)=>b.file===W&&b.line===A.line&&b.titlePath.length===A.titlePath.length&&b.titlePath.every((G0,B0)=>G0===A.titlePath[B0]));if(V0&&V0.attempt>=y0){if(p({type:"test_result",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,status:"failed",retry:V0.attempt-1,durationMs:V0.durationMs,errorMessage:V0.errorMessage,telemetryEvents:[]}),A.serialScopeId!==void 0)x.add(A.serialScopeId);continue}let O0=0;while(O0<h.length&&O0<A.scopes.length&&h[O0].id===A.scopes[O0].id)O0++;await E(O0,e),p({type:"test_begin",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,timeoutMs:e});let _0=null,N0=!1;for(let b=0;b<O0;b++)if(a.has(A.scopes[b].id)){_0=a.get(A.scopes[b].id);break}for(let b=O0;b<A.scopes.length;b++){let G0=A.scopes[b];if(h.push(G0),A.customFixtures&&Object.keys(A.customFixtures).length>0)g.set(G0.id,A.customFixtures);if(_0===null)for(let B0 of G0.beforeAllHooks)try{await O(B0,"beforeAll",e,A.customFixtures)}catch(Y0){_0=Y0,N0=!0,a.set(G0.id,Y0);break}else a.set(G0.id,_0)}if(_0!==null&&!N0){p({type:"test_result",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,status:"skipped",durationMs:0,telemetryEvents:[]});continue}if(_0!==null){if(A.serialScopeId!==void 0)x.add(A.serialScopeId);let b=_0 instanceof Error?_0.message:String(_0);p({type:"test_result",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,status:"failed",durationMs:0,errorMessage:b,telemetryEvents:[]});continue}let I0=C6(A);if(I0.needsBrowserContext||I0.needsBrowser)await i1($,_.socketPath,P,e);let E0=null;for(let b=V0?.attempt??0;b<y0;b++){let G0=Date.now(),B0=[q.basename(W,".ts"),...A.titlePath,j];if(b>0)B0.push(`retry${b}`);let Y0=_.repeatEachIndex?`-repeat${_.repeatEachIndex}`:"",o=q.join(_.resultsDir,p$(B0)+Y0),b0=_.matrixCell?.baseProject??_.projectName,h0=b0?Q.projects?.find((I)=>I.name===b0):void 0,S0=h0?.snapshotPathTemplate??Q.snapshotPathTemplate,y=Q.testDir?q.resolve(M,Q.testDir):M,i=h0?.snapshotDir??Q.snapshotDir??D.snapshotDir,q0=i?q.resolve(M,i):y,m={title:A.title,titlePath:A.titlePath,file:W,line:A.line,retry:b,projectName:j,project:{name:j,use:{...D}},..._.matrixCell?{matrixCell:{..._.matrixCell}}:{},workerIndex:_.workerIndex??0,parallelIndex:_.parallelIndex??0,repeatEachIndex:_.repeatEachIndex??0,outputDir:o,snapshotPath:(...I)=>{if(S0)return F6({template:S0,testDir:y,snapshotDir:q0,absFile:W,projectName:j,titlePath:A.titlePath,segments:I});if(_.matrixCell)return q6({absFile:W,snapshotDir:D.snapshotDir??"__screenshots__",projectName:j,segments:I});let U=q.join(q.dirname(W),D.snapshotDir??"__screenshots__",q.basename(W),...I);if(!i&&!w0.existsSync(U)){let w=`${W}-snapshots`;if(w0.existsSync(w)){let $0=q.resolve(w),v0=process.platform,F0=d0(j),U0=I[I.length-1]??"snapshot.png",r=q.extname(U0),Z1=r?U0.slice(0,-r.length):U0,Q1=I.slice(0,-1),G1=[q.join(w,...Q1,`${Z1}-${F0}-${v0}${r}`),q.join(w,...Q1,`${Z1}-${v0}${r}`),q.join(w,...I)];for(let n of G1){let d=q.resolve(n);if(d.startsWith($0+q.sep)&&w0.existsSync(d))return n}}}return U},timeout:A.timeoutMs??_.timeoutMs??Q.timeout??30000,expectedStatus:"passed",annotations:[...A.annotations],tags:[...A.tags],attachments:[],outputPath:(...I)=>{let U=q.join(o,...I);return w0.mkdirSync(q.dirname(U),{recursive:!0}),U},attach:async(I,U)=>{let w=U.contentType??(U.path?"application/octet-stream":"text/plain");if(U.path){m.attachments.push({name:I,contentType:w,path:q.resolve(U.path)});return}let $0=Buffer.isBuffer(U.body)?U.body:Buffer.from(String(U.body??""),"utf8");await Q0.mkdir(o,{recursive:!0});let v0=q.join(o,`attachment-${m.attachments.length+1}-${p$([I])}`),F0=await i$(_,v0,$0);m.attachments.push({name:I,contentType:w,path:F0,body:$0})}};_2();let J0=I1();if(D.testIdAttribute)k0.setTestIdAttribute(D.testIdAttribute);if((P==="webkit"||P==="ios-safari")&&D.locale&&!$.warnedWebkitLocale)$.warnedWebkitLocale=!0,console.error("[playright] note: on WebKit, `locale` is emulated for page JavaScript (navigator.language, Intl, Date); the Accept-Language request header keeps the system value.");let e1=null,X0={testInfo:m,engine:P,updateSnapshots:_.updateSnapshots,defaultExpectTimeout:Q.expect?.timeout??5000,snapshotDir:D.snapshotDir??"__screenshots__",hasSnapshotPathTemplate:Boolean(S0||_.matrixCell),defaultVisualOpts:Q.expect?.toMatchScreenshot,defaultToPass:Q.expect?.toPass,lastFailedLocator:void 0,lastExpected:void 0,lastActual:void 0,lastDiffPaths:void 0,lastNearMatches:void 0,softErrors:[],screenshotSeq:0};k_(X0);let N1=null,V1=null,l0=null,g0={...D},_1=u$(D.video),M0=n$(D.trace),v_=!1,__=null,f0=new Set,$_=(I,U=!1)=>{if(!I)return;if(!U&&f0.size>=64)return;if(U&&f0.size>=128)return;if(I.startsWith("/")){let w=I.length>1?I.replace(/\/+$/,""):I;if(w)f0.add(w.toLowerCase());return}if(I.startsWith("about:")||I.startsWith("data:")||I.startsWith("blob:"))return;try{let w=new URL(I),$0=w.pathname.length>1?w.pathname.replace(/\/+$/,""):w.pathname;if($0)f0.add($0.toLowerCase())}catch{}},v=null,H0=!1,x0,m_=[];try{let I=_.configPath?q.dirname(_.configPath):process.cwd();g0={...D};let U=null,w=[],$0=[],v0=async(n={})=>{let d={baseURL:"baseURL"in n?n.baseURL:g0.baseURL,extraHTTPHeaders:"extraHTTPHeaders"in n?n.extraHTTPHeaders:g0.extraHTTPHeaders,ignoreHTTPSErrors:"ignoreHTTPSErrors"in n?n.ignoreHTTPSErrors:g0.ignoreHTTPSErrors,storageState:"storageState"in n?n.storageState:g0.storageState},s=new o1,L0=await a1(d.storageState,I);s.add(L0?.cookies);let m0=new n0({baseURL:d.baseURL,extraHTTPHeaders:d.extraHTTPHeaders,ignoreHTTPSErrors:d.ignoreHTTPSErrors,cookies:R1(s),timeout:n.timeout});return $0.push(m0),m0},F0=[],U0=[],r={active:!1},Z1=E_({client:N,socketPath:_.socketPath,engine:P,configDir:I,baseUse:()=>g0,mainContext:()=>U,extraContexts:w,extraTracedContexts:F0,autoTrace:()=>({enabled:d$(M0.mode,b),screenshots:M0.screenshots,snapshots:M0.snapshots,sources:M0.sources,title:A.titlePath.join(" › ")}),browserCdpSessions:U0,browserTracingState:r,ensureWarmed:()=>i1($,_.socketPath,P,e),onVisitedRoutes:(n)=>{for(let d of n)$_(d,!0)}});e1=async()=>{let n=!H0&&(!!v||X0.softErrors.length>0),d=!H0&&l$(M0.mode,b,n);for(let s=0;s<F0.length;s++){let L0=F0[s];if(!L0.isTracingActive())continue;try{if(d){let m0=m.outputPath(`trace-context-${s+1}.zip`);if(await L0.tracing.stop({path:m0}),w0.existsSync(m0))m.attachments.push({name:`trace-context-${s+1}`,contentType:"application/zip",path:m0})}else await L0.tracing.stop()}catch{}}if(r.active)r.active=!1,await N.send("default","browser_stop_tracing",{engine:P},{privileged:!0}).catch(()=>{return});for(let s of U0)await s.detach().catch(()=>{return});await b_(w);for(let s of $0)await s.dispose()};let Q1=(A.timeoutMs??_.timeoutMs??Q.timeout??30000)*(A.slow?3:1);if(A.slow)m.__slowApplied=!0;await P6(A,I0,{__createBrowserFixtures:async(n)=>{let d={...D};for(let L0 of e0)if(L0 in n)d[L0]=n[L0];g0=d,_1=u$(d.video),M0=n$(d.trace);let s={};if(I0.needsBrowserContext){let m0=c$(_1.mode,b)?{dir:o,..._1.size?{size:_1.size}:{}}:void 0,u0=await K2(N,_.socketPath,P,d,I,m0);N1=u0.sessionId,V1=u0.context,l0=u0.page,U=u0.context;let d_=t_(d.mock,process.env.PLAYRIGHT_MOCK,process.env.PLAYRIGHT_MOCK_DIR);if(d_){let T2=`${q.relative(process.cwd(),W).replace(/\\/g,"/")}::${A.titlePath.join(" › ")}`;__=await U1.attach(u0.context,T2,process.cwd(),d_)}if(d$(M0.mode,b))await u0.context.tracing.start({title:A.titlePath.join(" › "),screenshots:M0.screenshots,snapshots:M0.snapshots,sources:M0.sources}),v_=!0;s.page=u0.page,s.context=u0.context}if(I0.needsRequest)s.request=await v0();return s},baseURL:D.baseURL,browserName:P,browser:Z1,playwright:{request:{newContext:v0},selectors:k0},storageState:D.storageState,extraHTTPHeaders:D.extraHTTPHeaders,ignoreHTTPSErrors:D.ignoreHTTPSErrors,viewport:D.viewport,deviceScaleFactor:D.deviceScaleFactor,locale:D.locale,timezoneId:D.timezoneId,colorScheme:D.colorScheme,offline:D.offline,geolocation:D.geolocation,userAgent:D.userAgent,isMobile:D.isMobile,hasTouch:D.hasTouch,httpCredentials:D.httpCredentials,javaScriptEnabled:D.javaScriptEnabled,recordHar:D.recordHar,trace:D.trace,video:D.video,mock:D.mock},m,k,$.workerFixtures,W0,Q1,(n)=>{let d=new Set;if(N1)d.add(N1);for(let s of[...U?[U]:[],...w])for(let L0 of s.pages())d.add(L0.sessionId);$2(n,[...d])},D)}catch(I){if(I instanceof Error&&I.message.startsWith("__PR_SKIP__:"))H0=!0;else v=I}finally{if(!H0&&v===null&&X0.softErrors.length===0){let U;try{U=Y2(g0.audit,process.env.PLAYRIGHT_AUDIT)}catch(w){v=w,U=void 0}if(U){let w=l0&&!l0.isClosed()?l0:V1?V1.pages().find((F0)=>!F0.isClosed())??null:null,$0=w?w.url():"";if(w&&!(!$0||$0==="about:blank")){let U0;try{let r=await Promise.race([J2(w,U),new Promise((G1,n)=>{U0=setTimeout(()=>n(Error("Quality gate audit timed out after 15000ms")),15000)})]);await Q0.mkdir(o,{recursive:!0});let Z1=Buffer.from(JSON.stringify(r,null,2),"utf8"),Q1=await i$(_,q.join(o,"playright-audit.json"),Z1);if(m.attachments.push({name:"playright-audit",contentType:"application/json",path:Q1}),!r.passed)if(r.mode==="warn"){let G1=r.failures.join(`

`);m.annotations.push({type:"audit-warning",description:G1}),process.stderr.write(`[playright audit warning] ${A.titlePath.join(" › ")}:
${G1}
`)}else v=Error(r.failures.join(`

`))}catch(r){v=r}finally{if(U0!==void 0)clearTimeout(U0)}}}}if(l0&&!l0.isClosed())$_(l0.url(),!0);if(__&&!H0&&v===null&&X0.softErrors.length===0)try{await __.flush()}catch(U){v=U}if(k0.setTestIdAttribute(J0),k_(null),e1)await e1();let I=V1;if(I&&v_&&I.isTracingActive()){let U=!H0&&(!!v||X0.softErrors.length>0);try{if(!H0&&l$(M0.mode,b,U)){let w=m.outputPath("trace.zip");if(await I.tracing.stop({path:w}),w0.existsSync(w))m.attachments.push({name:"trace",contentType:"application/zip",path:w})}else await I.tracing.stop()}catch{}}if(I)try{await I.close()}catch{}}if(!H0&&X0.softErrors.length>0){let I=X0.softErrors.map((U,w)=>`Soft assertion ${w+1}: ${U.message}`).join(`
`);if(v===null)v=X0.softErrors.length===1?X0.softErrors[0]:Error(I);else{let U=v instanceof Error?v.message:String(v);v=Error(`${U}
${I}`)}}if(N1)try{if(v&&D.screenshot!=="off"){await Q0.mkdir(o,{recursive:!0}),x0=q.join(o,"failure-som.webp");let U=(w)=>{try{return w0.lstatSync(w),!0}catch{return!1}};if(_.retentionDir&&U(x0)){let w=q.join(o,`${Date.now()}-failure-som.webp`),$0=1;while(U(w))w=q.join(o,`${Date.now()}${$0++}-failure-som.webp`);x0=w}}let I=await N.send(N1,"release_test_context",{capture_failure_snap:x0},{privileged:!0});if(m_=I.data?.payload??[],Array.isArray(I.visited_routes)){for(let U of I.visited_routes)if(typeof U==="string"&&U)$_(U,!0)}}catch{}if(x0&&!w0.existsSync(x0))x0=void 0;let Z_=Q.preserveOutput??"always",u_=!H0&&!!v,c_=V1;if(c_&&c$(_1.mode,b)){for(let I of c_.videos())if(_1.mode==="retain-on-failure"&&!u_)await I.delete().catch(()=>{});else if(!H0)try{let U=await I.path();if(U&&w0.existsSync(U))m.attachments.push({name:"video",contentType:"video/webm",path:U})}catch{}}let z2=m.annotations.some((I)=>I.type==="audit-warning");if(Z_==="never"||Z_==="failures-only"&&!u_&&!z2){if(await Q0.rm(o,{recursive:!0,force:!0}).catch(()=>{}),Z_==="never")x0=void 0}let $1=m.attachments.filter((I)=>typeof I.path==="string"&&w0.existsSync(I.path)).map((I)=>({name:I.name,contentType:I.contentType,path:I.path})),Q_=Date.now()-G0;if(H0){E0={type:"test_result",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,status:"skipped",durationMs:Q_,telemetryEvents:[],...$1.length>0?{attachments:$1}:{}};break}if(!v){E0={type:"test_result",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,status:"passed",retry:b,durationMs:Q_,telemetryEvents:[],...f0.size>0?{visitedRoutes:[...f0]}:{},...$1.length>0?{attachments:$1}:{}};break}let n_=v instanceof Error?v.message:String(v),G_=v instanceof e$||typeof v==="object"&&v!==null&&v.name==="PlayRightRpcError"?v:null;if(E0={type:"test_result",file:W,line:A.line,title:A.title,titlePath:A.titlePath,projectName:j,engine:P,status:"failed",retry:b,durationMs:Q_,errorMessage:n_,errorLocation:U6(v,W),locator:X0.lastFailedLocator,expected:X0.lastExpected??G_?.expected,actual:X0.lastActual??G_?.actual,nearMatches:X0.lastNearMatches??G_?.nearMatches,failureSomPath:x0,diffPaths:X0.lastDiffPaths,telemetryEvents:m_,...f0.size>0?{visitedRoutes:[...f0]}:{},...$1.length>0?{attachments:$1}:{}},/A snapshot doesn't exist at /.test(n_))break}if(E0){if(p(E0),E0.status==="failed"&&A.serialScopeId!==void 0)x.add(A.serialScopeId)}}}finally{await E(0,_.timeoutMs??Q.timeout??30000),k0.setTestIdAttribute(F),await b_(c);for(let A of R)await A.dispose()}p({type:"file_done",file:L})}if(K.length>0)throw K[0]}async function k6(_){let $=R6.createInterface({input:process.stdin,crlfDelay:1/0});try{for await(let Z of $){let Q=Z.trim();if(!Q)continue;let G;try{G=JSON.parse(Q)}catch(Y){p({type:"job_done",ok:!1,error:`Invalid persistent worker command: ${Y instanceof Error?Y.message:String(Y)}`});continue}if(G.type==="shutdown")break;if(G.type==="run"&&G.job)try{await L2(G.job,_),p({type:"job_done",ok:!0})}catch(Y){p({type:"job_done",ok:!1,error:Y instanceof Error?Y.stack??Y.message:String(Y)})}}}finally{$.close()}}async function y6(){process.on("unhandledRejection",(Q)=>{if(W1(Q))return;console.error(Q),process.exit(1)});let _=process.env.PLAYRIGHT_WORKER_JOB,$=process.env.PLAYRIGHT_WORKER_PERSISTENT==="1"&&!_,Z=S6($);try{if($){await k6(Z);let X=await r$(Z);if(X.length>0)for(let K of X)console.error(K);return}if(!_)throw Error("PLAYRIGHT_WORKER_JOB not set");let Q=JSON.parse(_),G=null,Y=!1;try{await L2(Q,Z)}catch(X){G=X,Y=!0}let J=await r$(Z);if(Y)throw G;if(J.length>0)throw J[0]}finally{Z.client?.close(),Z.client=null}}var t$=(_)=>{process.exitCode=_;let $=!1,Z=()=>{if($)return;$=!0,process.exit(_)},Q=()=>{if(!process.stdout.isTTY)process.stdout.end(Z);else process.stdout.write("",Z)};if(_!==0&&!process.stderr.isTTY)process.stderr.write("",Q);else Q();setTimeout(Z,2000).unref?.()};y6().then(()=>t$(0),(_)=>{console.error(_),t$(1)});
