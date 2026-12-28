import"./index-3jpa8xg6.js";import h from"node:crypto";import y from"node:net";import r from"node:tls";var d="__pr_ws_route_bridge",f=/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/,m=65536,b=67108864,p=123,g=4096;function i(J){return typeof J==="number"&&(J===1000||J>=3000&&J<=4999)}function l(J,z){let Z=Buffer.from(J,"utf8");if(Z.length<=z)return Z;let j=z;while(j>0&&(Z[j]&192)===128)j--;return Z.subarray(0,j)}function n(J,z,Z){let j=globalThis.WebSocket,$=z.length>0?new j(J,z):new j(J);$.binaryType="arraybuffer";let I=!1,U=!1,P=null,M=[],_=(q,F)=>{if(U)return;try{if(i(q)){let R=l(F??"",p).toString("utf8");$.close(q,R)}else $.close()}catch{try{$.close()}catch{}}};return $.addEventListener("open",()=>{I=!0,Z.onOpen($.protocol||"",$.extensions||"");while(M.length>0&&$.readyState===j.OPEN){let q=M.shift();try{$.send(q)}catch{break}}if(P){let q=P;P=null,_(q.code,q.reason)}}),$.addEventListener("message",(q)=>{let F=q.data;if(typeof F==="string")Z.onMessage(F);else if(F instanceof ArrayBuffer)Z.onMessage(Buffer.from(F));else if(ArrayBuffer.isView(F))Z.onMessage(Buffer.from(F.buffer,F.byteOffset,F.byteLength));else if(typeof Blob<"u"&&F instanceof Blob)F.arrayBuffer().then((R)=>Z.onMessage(Buffer.from(R))).catch(()=>{});else Z.onMessage(String(F))}),$.addEventListener("error",()=>{if(!U)Z.onError()}),$.addEventListener("close",(q)=>{if(U)return;U=!0,Z.onClose(q.code??1005,q.reason??"",!!q.wasClean)}),{send(q){if(U)return;if(!I){M.push(q);return}if($.readyState===j.OPEN)try{$.send(q)}catch{}},close(q,F){if(U)return;if(!I){P={code:q,reason:F},_(q,F);return}_(q,F)},terminate(){if(U)return;U=!0;try{$.close()}catch{}}}}function s(J,z,Z,j=!1){let $=z.filter((Q)=>f.test(Q)),I=new URL(J),U=I.protocol==="wss:",P=I.port?Number(I.port):U?443:80,M=I.hostname,_=`${I.pathname||"/"}${I.search||""}`,q=h.randomBytes(16).toString("base64"),F=h.createHash("sha1").update(q+"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64"),R=U?r.connect({host:M,port:P,rejectUnauthorized:!j,...y.isIP(M)===0?{servername:M}:{}}):y.connect({host:M,port:P}),x=!1,L=!1,K=Buffer.alloc(0),k=null,B=[],T=0,C=[],E=null,A=(Q,G,X)=>{if(L)return;L=!0;try{R.destroy()}catch{}Z.onClose(Q,G,X)},v=(Q,G)=>{if(L||R.destroyed)return;let X=G.length,Y=h.randomBytes(4),w=6;if(X>=126&&X<65536)w+=2;else if(X>=65536)w+=8;let V=Buffer.allocUnsafe(w+X);V[0]=128|Q&15;let N=2;if(X<126)V[1]=128|X;else if(X<65536)V[1]=254,V.writeUInt16BE(X,2),N=4;else V[1]=255,V.writeBigUInt64BE(BigInt(X),2),N=10;Y.copy(V,N),N+=4;for(let O=0;O<X;O++)V[N+O]=G[O]^Y[O&3];try{R.write(V)}catch{}},u=(Q)=>{if(typeof Q==="string")v(1,Buffer.from(Q,"utf8"));else v(2,Buffer.from(Q))},S=(Q,G)=>{if(i(Q)){let X=l(G??"",p),Y=Buffer.allocUnsafe(2+X.length);Y.writeUInt16BE(Q,0),X.copy(Y,2),v(8,Y)}else v(8,Buffer.alloc(0))},c=()=>{while(!L){if(K.length<2)return;let Q=K[0],G=K[1],X=(Q&128)!==0,Y=Q&15,w=(G&128)!==0,V=G&127,N=2;if(V===126){if(K.length<4)return;V=K.readUInt16BE(2),N=4}else if(V===127){if(K.length<10)return;let D=K.readBigUInt64BE(2);if(D>BigInt(b)){Z.onError(),A(1009,"Message too big",!1);return}V=Number(D),N=10}if(V>b){Z.onError(),A(1009,"Message too big",!1);return}let O=w?4:0;if(K.length<N+O+V)return;let W=Buffer.from(K.subarray(N+O,N+O+V));if(w){let D=K.subarray(N,N+4);for(let H=0;H<W.length;H++)W[H]^=D[H&3]}if(K=K.subarray(N+O+V),Y===8){let D=1005,H="";if(W.length>=2)D=W.readUInt16BE(0),H=W.subarray(2).toString("utf8");S(D,H),A(D,H,!0);return}if(Y===9){v(10,W);continue}if(Y===10)continue;if(Y===0){if(k===null)continue;if(T+=W.length,T>b){k=null,B=[],T=0,Z.onError(),A(1009,"Message too big",!1);return}if(B.push(W),X){let D=Buffer.concat(B),H=k;k=null,B=[],T=0,Z.onMessage(H===1?D.toString("utf8"):D)}continue}if(Y===1||Y===2)if(X)Z.onMessage(Y===1?W.toString("utf8"):W);else k=Y,B=[W],T=W.length}};return R.on("connect",()=>{let Q=[`GET ${_} HTTP/1.1`,`Host: ${I.host}`,"Upgrade: websocket","Connection: Upgrade",`Sec-WebSocket-Key: ${q}`,"Sec-WebSocket-Version: 13"];if($.length>0)Q.push(`Sec-WebSocket-Protocol: ${$.join(", ")}`);Q.push("",""),R.write(Q.join(`\r
`))}),R.on("data",(Q)=>{if(K=K.length===0?Q:Buffer.concat([K,Q]),!x){let G=K.indexOf(`\r
\r
`);if(G===-1){if(K.length>m)Z.onError(),A(1006,"WebSocket handshake too large",!1);return}if(G>m){Z.onError(),A(1006,"WebSocket handshake too large",!1);return}let X=K.subarray(0,G).toString("utf8");K=K.subarray(G+4);let Y=X.split(`\r
`);if(!(Y[0]??"").includes(" 101 ")){Z.onError(),A(1006,"WebSocket handshake failed",!1);return}let V=new Map;for(let D=1;D<Y.length;D++){let H=Y[D].indexOf(":");if(H>0)V.set(Y[D].slice(0,H).trim().toLowerCase(),Y[D].slice(H+1).trim())}let N=(V.get("upgrade")??"").toLowerCase(),O=(V.get("connection")??"").toLowerCase().split(",").map((D)=>D.trim());if(N!=="websocket"||!O.includes("upgrade")){Z.onError(),A(1006,"Invalid WebSocket upgrade headers",!1);return}if(V.get("sec-websocket-accept")!==F){Z.onError(),A(1006,"Invalid Sec-WebSocket-Accept",!1);return}let W=V.get("sec-websocket-protocol");if(W!==void 0&&!$.includes(W)){Z.onError(),A(1006,"Unexpected Sec-WebSocket-Protocol",!1);return}x=!0,Z.onOpen(W??"",V.get("sec-websocket-extensions")??"");while(C.length>0&&!L)u(C.shift());if(E){let D=E;E=null,S(D.code,D.reason),R.end()}}c()}),R.on("error",()=>{if(!L)Z.onError()}),R.on("close",()=>{A(1006,"",!1)}),{send(Q){if(L)return;if(!x){C.push(Q);return}u(Q)},close(Q,G){if(L)return;if(!x){E={code:Q,reason:G};return}S(Q,G),R.end()},terminate(){if(L)return;L=!0;try{R.destroy()}catch{}}}}function a(J,z,Z,j=!1){let $=typeof globalThis.Bun<"u",I=j&&J.toLowerCase().startsWith("wss:");if(!$&&!I&&typeof globalThis.WebSocket==="function")return n(J,z,Z);return s(J,z,Z,j)}class t{id;url;protocols;pageRoute;ignoreHTTPSErrors;pageQueue=[];preOpenPageQueue=[];pullWaiter=null;pageOpened=!1;pageClosed=!1;pageSentClose=!1;pageMessageHandler=null;pageCloseHandler=null;serverConnected=!1;serverClosed=!1;upstream=null;serverMessageHandler=null;serverCloseHandler=null;disposed=!1;constructor(J,z,Z,j=!1){this.id=J,this.url=z,this.protocols=Z,this.ignoreHTTPSErrors=j,this.pageRoute={url:()=>this.url,send:($)=>{this.sendToPage($)},close:async($)=>{this.closePage($)},onMessage:($)=>{this.pageMessageHandler=$},onClose:($)=>{this.pageCloseHandler=$},connectToServer:()=>this.connectToServer()}}onHandlerSettled(){if(this.disposed||this.serverConnected||this.pageOpened||this.pageClosed)return;this.emitPageOpen("","")}pullEvents(){if(this.pageQueue.length>0){let J=this.pageQueue;return this.pageQueue=[],Promise.resolve(J)}if(this.disposed||this.pageClosed)return Promise.resolve([]);if(this.pullWaiter)clearTimeout(this.pullWaiter.timer),this.pullWaiter.resolve([]),this.pullWaiter=null;return new Promise((J)=>{let z=setTimeout(()=>{if(this.pullWaiter?.resolve===J)this.pullWaiter=null,J([])},15000);z.unref?.(),this.pullWaiter={resolve:J,timer:z}})}handlePageMessage(J,z){if(this.disposed)return;let Z=J==="binary"?Buffer.from(z,"base64"):z;if(this.pageMessageHandler)Promise.resolve(this.pageMessageHandler(Z)).catch(()=>{});else if(this.upstream&&!this.serverClosed)this.upstream.send(Z)}handlePageClose(J,z){if(this.disposed||this.pageSentClose)return;if(this.pageSentClose=!0,this.pageCloseHandler){Promise.resolve(this.pageCloseHandler(J,z)).catch(()=>{}).finally(()=>{if(!this.pageClosed)this.closePage({code:J??1000,reason:z??""})});return}if(this.upstream&&!this.serverClosed)this.closeServer({code:J,reason:z});else if(!this.pageClosed)this.closePage({code:J??1000,reason:z??""})}dispose(){if(this.disposed)return;if(this.disposed=!0,this.upstream)this.upstream.terminate(),this.upstream=null;if(this.serverClosed=!0,this.pullWaiter)clearTimeout(this.pullWaiter.timer),this.pullWaiter.resolve([]),this.pullWaiter=null;this.pageQueue=[],this.preOpenPageQueue=[]}pushToPage(J){if(this.disposed)return;if(this.pullWaiter){let{resolve:z,timer:Z}=this.pullWaiter;if(clearTimeout(Z),this.pullWaiter=null,this.pageQueue.length>0){let j=[...this.pageQueue,J];this.pageQueue=[],z(j)}else z([J]);return}if(this.pageQueue.length>=g){if(J.type==="close"){let z=this.pageQueue[0]?.type==="open"?this.pageQueue[0]:null;this.pageQueue=z?[z,J]:[J]}else if(J.type==="message"){let z=this.pageQueue[0]?.type==="open"?1:0;if(z<this.pageQueue.length)this.pageQueue.splice(z,1);this.pageQueue.push(J)}return}this.pageQueue.push(J)}emitPageOpen(J,z){if(this.pageOpened||this.pageClosed||this.disposed)return;if(this.pageOpened=!0,this.pushToPage({type:"open",protocol:J,extensions:z}),this.preOpenPageQueue.length>0){let Z=this.preOpenPageQueue;this.preOpenPageQueue=[];for(let j of Z)this.pushToPage(j)}}sendToPage(J){if(this.pageClosed||this.disposed)return;let z=typeof J==="string"?{type:"message",kind:"text",data:J}:{type:"message",kind:"binary",data:Buffer.from(J).toString("base64")};if(!this.pageOpened){if(this.serverConnected){if(this.preOpenPageQueue.length>=g)this.preOpenPageQueue.shift();this.preOpenPageQueue.push(z);return}this.emitPageOpen("","")}this.pushToPage(z)}closePage(J){if(this.pageClosed||this.disposed)return;this.pageClosed=!0;let z=J?.code??1000,Z=J?.reason??"",j=z===1000||z>=3000&&z<=4999;this.pushToPage({type:"close",code:z,reason:Z,wasClean:j})}closeServer(J){if(this.serverClosed||!this.upstream)return;this.serverClosed=!0,this.upstream.close(J?.code,J?.reason)}connectToServer(){if(this.serverConnected)throw Error("WebSocketRoute.connectToServer: already connected to server");return this.serverConnected=!0,this.upstream=a(this.url,this.protocols,{onOpen:(z,Z)=>{if(this.disposed)return;this.emitPageOpen(z,Z)},onMessage:(z)=>{if(this.disposed)return;if(this.serverMessageHandler)Promise.resolve(this.serverMessageHandler(z)).catch(()=>{});else this.sendToPage(z)},onError:()=>{if(this.disposed||this.pageClosed)return;this.pushToPage({type:"error"})},onClose:(z,Z,j)=>{if(this.serverClosed=!0,this.disposed)return;if(this.serverCloseHandler)Promise.resolve(this.serverCloseHandler(z,Z)).catch(()=>{});else if(!this.pageClosed)this.pageClosed=!0,this.pushToPage({type:"close",code:z,reason:Z,wasClean:j})}},this.ignoreHTTPSErrors),{url:()=>this.url,send:(z)=>{if(this.disposed||this.serverClosed||!this.upstream)return;this.upstream.send(typeof z==="string"?z:Buffer.from(z))},close:async(z)=>{this.closeServer(z)},onMessage:(z)=>{this.serverMessageHandler=z},onClose:(z)=>{this.serverCloseHandler=z},connectToServer:()=>{throw Error("WebSocketRoute.connectToServer: cannot be called on a server-side WebSocketRoute")}}}}class o{pageRoutes=[];getContextRoutes;matchesUrl;ignoreHTTPSErrors;connections=new Map;disposed=!1;constructor(J,z,Z=!1){this.getContextRoutes=J,this.matchesUrl=z,this.ignoreHTTPSErrors=Z}addPageRoute(J){this.pageRoutes.push(J)}findMatch(J){for(let Z=this.pageRoutes.length-1;Z>=0;Z--)if(this.matchesUrl(J,this.pageRoutes[Z].matcher))return this.pageRoutes[Z];let z=this.getContextRoutes();for(let Z=z.length-1;Z>=0;Z--)if(this.matchesUrl(J,z[Z].matcher))return z[Z];return null}async handleBridgeCall(J,z){if(this.disposed){if(J==="open")return{matched:!1};if(J==="pull")return[];return null}let Z=typeof z?.id==="string"?z.id:"";if(J==="open"){if(!Z)return{matched:!1};let $=typeof z?.url==="string"?z.url:"",I=Array.isArray(z?.protocols)?z.protocols.map((q)=>String(q)):[];for(let q of I)if(!f.test(q))return{matched:!1};let U=this.findMatch($);if(!U)return{matched:!1};let P=this.connections.get(Z);if(P)P.dispose(),this.connections.delete(Z);let M=new t(Z,$,I,this.ignoreHTTPSErrors);this.connections.set(Z,M);let _;try{_=Promise.resolve(U.handler(M.pageRoute))}catch(q){_=Promise.reject(q)}return _.then(()=>{M.onHandlerSettled()}).catch(()=>{M.onHandlerSettled()}),{matched:!0}}let j=this.connections.get(Z);if(!j)return J==="pull"?[]:null;if(J==="pull"){let $=await j.pullEvents();if($.some((I)=>I.type==="close"))this.connections.delete(Z);return $}if(J==="send"){let $=z?.kind==="binary"?"binary":"text",I=typeof z?.data==="string"?z.data:"";return j.handlePageMessage($,I),null}if(J==="close"){let $=typeof z?.code==="number"?z.code:void 0,I=typeof z?.reason==="string"?z.reason:void 0;if(j.handlePageClose($,I),z?.unload===!0)j.dispose(),this.connections.delete(Z);return null}return null}dispose(){if(this.disposed)return;this.disposed=!0;for(let J of this.connections.values())J.dispose();this.connections.clear()}}var Zz=`(() => {
  if (globalThis.__prWsRouteInstalled) return;
  globalThis.__prWsRouteInstalled = true;

  const NativeWebSocket = globalThis.WebSocket;
  if (typeof NativeWebSocket !== 'function') return;

  const BINDING = ${JSON.stringify(d)};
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
})();`;export{o as WsRouteManager,Zz as WS_ROUTE_INIT_SCRIPT,d as WS_ROUTE_BINDING_NAME};
