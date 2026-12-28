import http from "node:http";
http.createServer((q, r) => {
  const u = new URL(q.url, "http://x");
  if (u.pathname === "/api") { r.setHeader("content-type", "application/json"); return r.end('{"ok":true}'); }
  if (u.pathname === "/redir") { r.writeHead(302, { location: "/api" }); return r.end(); }
  if (u.pathname === "/500") { r.writeHead(500); return r.end("non"); }
  if (u.pathname === "/favicon.ico") { r.writeHead(204); return r.end(); }
  r.setHeader("content-type", "text/html; charset=utf-8");
  r.end("<!doctype html><title>T</title><h1>Salut</h1><label>Nom<input></label>");
}).listen(39978, "127.0.0.1");
