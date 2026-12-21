// bench/device recorder for real phones (bench/device/README.md). Plain script, no imports.
//
// Installed BEFORE the app runs (it defines `__tandemPerf`, which the app checks at start to
// have its decode worker report stamp arrivals): the phone app built with
// `--features bench-recorder` injects it as an initialization script. Then, in Safari Web
// Inspector attached to the phone:  __benchDevice.report()  after a `stream 300 100` turn,
// some thread switches and some typing.
//
// Measures the device-local segments only (no clock sync needed):
//   frameToPaint   decode-worker arrival -> painted (SPEC §0 phone: p95 <= 2 frames)
//   keystroke      keydown timestamp -> painted     (<= 33 ms)
//   switch         tap on a thread row -> its items painted (cached/uncached are told apart by
//                  whether the thread was opened before in this session; <= 200 / 600 ms)
//   tokenToPixels  harness emit -> painted, only meaningful if the phone and the daemon host
//                  clocks agree (both on NTP); reported with that caveat.
// "Painted" = the first task after the rendering update that showed the change, as in
// apps/ui/e2e-bench/shared.ts `installRecorders`.
(function () {
  "use strict";
  if (window.__benchDevice) return;
  window.__tandemPerf = { arrivals: [] };
  var epoch = function () { return performance.timeOrigin + performance.now(); };
  var stamps = new Map();
  var keys = [];
  var switches = [];
  var opened = new Set();
  var mc = new MessageChannel();
  var queue = [];
  mc.port1.onmessage = function () { var q = queue.splice(0); for (var i = 0; i < q.length; i++) q[i](); };
  var afterFrame = function (f) { queue.push(f); mc.port2.postMessage(0); };
  var native = window.requestAnimationFrame.bind(window);
  var nextPaint = function (cb) { native(function () { afterFrame(function () { cb(epoch()); }); }); };
  var re = /~T(\d{13,17})~/g;
  var scan = function (text) {
    if (!text || text.indexOf("~T") < 0) return;
    var fresh = [];
    var m;
    re.lastIndex = 0;
    while ((m = re.exec(text))) {
      var s = Number(m[1]);
      if (!stamps.has(s)) { var r = { paint: NaN }; stamps.set(s, r); fresh.push(r); }
    }
    if (fresh.length) nextPaint(function (t) { for (var i = 0; i < fresh.length; i++) fresh[i].paint = t; });
  };
  var observe = function () {
    new MutationObserver(function (recs) {
      for (var i = 0; i < recs.length; i++) {
        var r = recs[i];
        if (r.type === "characterData") scan(r.target.textContent);
        for (var j = 0; j < r.addedNodes.length; j++) scan(r.addedNodes[j].textContent);
      }
    }).observe(document.documentElement, { subtree: true, childList: true, characterData: true });
  };
  if (document.documentElement) observe(); else addEventListener("DOMContentLoaded", observe);
  document.addEventListener("keydown", function (ev) {
    var t0 = performance.timeOrigin + ev.timeStamp;
    nextPaint(function (t) { keys.push(t - t0); });
  }, true);
  // Thread switch: a tap on a phone thread row, until the thread screen shows items.
  document.addEventListener("click", function (ev) {
    var a = ev.target && ev.target.closest && ev.target.closest("a.phone-thread[data-thread]");
    if (!a) return;
    var id = a.getAttribute("data-thread");
    var t0 = performance.timeOrigin + ev.timeStamp;
    var cached = opened.has(id);
    opened.add(id);
    var obs = new MutationObserver(function () {
      var view = document.querySelector('[data-thread-view="' + id + '"]');
      if (!view || !view.querySelector(".item")) return;
      obs.disconnect();
      nextPaint(function (t) { switches.push({ cached: cached, ms: t - t0 }); });
    });
    obs.observe(document.body, { subtree: true, childList: true });
  }, true);
  var stats = function (v) {
    var s = v.slice().sort(function (a, b) { return a - b; });
    var q = function (p) { return s.length ? Math.round(s[Math.min(s.length - 1, Math.floor(s.length * p))] * 10) / 10 : null; };
    return { n: s.length, p50: q(0.5), p95: q(0.95), max: s.length ? Math.round(s[s.length - 1] * 10) / 10 : null };
  };
  window.__benchDevice = {
    report: function () {
      var at = new Map(window.__tandemPerf.arrivals);
      var f2p = [], t2p = [];
      stamps.forEach(function (r, s) {
        if (isNaN(r.paint)) return;
        t2p.push(r.paint - s / 1000);
        if (at.has(s)) f2p.push(r.paint - at.get(s));
      });
      var out = {
        userAgent: navigator.userAgent,
        viewport: { w: innerWidth, h: innerHeight, dpr: devicePixelRatio },
        frameToPaintMs: stats(f2p),
        keystrokeMs: stats(keys),
        switchCachedMs: stats(switches.filter(function (x) { return x.cached; }).map(function (x) { return x.ms; })),
        switchUncachedMs: stats(switches.filter(function (x) { return !x.cached; }).map(function (x) { return x.ms; })),
        tokenToPixelsMs_needsSyncedClocks: stats(t2p),
        budgets: { frameToPaintP95: 33.3, keystrokeP95: 33, switchCachedP95: 200, switchUncachedP95: 600, tokenToPixels: "RTT + 60" },
      };
      console.log("[bench/device] " + JSON.stringify(out));
      return out;
    },
    reset: function () { stamps.clear(); keys.length = 0; switches.length = 0; window.__tandemPerf.arrivals.length = 0; },
  };
})();
