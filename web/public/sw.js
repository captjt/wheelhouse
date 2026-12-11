// Wheelhouse's service worker: shows pushes from the hub, and opens the
// docket on a tap. It caches nothing of the app: the app is always the
// hub's own. It takes images shared to Wheelhouse from the phone's share
// sheet (the manifest's share_target): they wait in a cache of their own
// until the Share page (#/share) picks them up and clears it.
self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

// Where a push opens: a path in this app, never another site. A push
// another Mac sealed for the phone passes the phone's origin unread
// (docs/fleet.md, "One app on the phone"), so it's checked here.
const inApp = (u) => {
  if (typeof u !== "string" || !u.startsWith("/") || u.startsWith("//") || u.includes("\\") || u.length > 200) return "/";
  try {
    return new URL(u, self.location.origin).origin === self.location.origin ? u : "/";
  } catch {
    return "/";
  }
};
const text = (v, n) => (typeof v === "string" ? v.slice(0, n) : "");

self.addEventListener("push", (e) => {
  let d = {};
  try {
    d = e.data ? e.data.json() : {};
  } catch {
    d = { body: e.data && e.data.text() };
  }
  if (!d || typeof d !== "object") d = {};
  e.waitUntil(
    self.registration.showNotification(text(d.title, 200) || "Wheelhouse", {
      body: text(d.body, 2000),
      tag: text(d.tag, 200) || undefined,
      data: { url: inApp(d.url) },
      icon: "/icon-192.png",
      badge: "/icon-192.png",
    }),
  );
});

self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  const url = inApp(e.notification.data && e.notification.data.url);
  e.waitUntil(
    (async () => {
      const wins = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
      for (const w of wins) {
        w.postMessage({ open: url });
        return w.focus();
      }
      return self.clients.openWindow(url);
    })(),
  );
});

// Shared from another app: the images kept for the Share page, which reads
// them with the app's own headers, then opens it. Nothing is sent to the hub
// from here. A worker can't tell the share sheet from another site's form
// posting here (the browser adds Sec-Fetch-* after the worker), so only
// images come through, never words, and the Share page says where they came
// from: nothing is typed for you.
const SHARE_CACHE = "wh-share";
const MAX_SHARED = 10;
const SENDABLE = /^image\/(png|jpeg|gif|webp|heic|heif|avif)$/;
self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== "POST" || url.origin !== self.location.origin || url.pathname !== "/share-target") return;
  e.respondWith(
    (async () => {
      try {
        const form = await e.request.formData();
        const c = await caches.open(SHARE_CACHE);
        for (const k of await c.keys()) await c.delete(k);
        let n = 0;
        for (const f of form.getAll("images")) {
          if (typeof f === "string" || !SENDABLE.test(f.type) || n >= MAX_SHARED) continue;
          await c.put(`/share-inbox/file/${n++}`, new Response(f, { headers: { "content-type": f.type, "x-name": encodeURIComponent(f.name || "shared") } }));
        }
      } catch (err) {
        // The Share page says nothing came.
        console.error("share-target:", err);
      }
      return Response.redirect("/#/share", 303);
    })(),
  );
});
