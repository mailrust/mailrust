// SPDX-License-Identifier: AGPL-3.0-only
// The browser service worker.
//
// It lives apart from tabs, so a notification arrives even when
// the tab is closed, and on a phone even when the browser itself is closed. A page cannot
// do that: it simply is not in memory.
//
// Besides notifications there is a cache here, but exactly as much as it
// can be honest.
//
// The look (styles, fonts, icons) goes into the cache and is always served from it:
// it does not go stale between two visits and cannot lie.
//
// Mail pages only as "network, and if there is none, the saved copy". And
// the saved copy is not served silently: a bar appears on top saying "offline,
// shown as of such and such time". Yesterday's email list passed off as
// today's is not offline mode but a lie; the same with a time mark is
// normal work on the subway.
//
// Nothing foreign gets into the cache: each origin has its own, and on signing out
// of the mailbox we erase it entirely.

var SHELL = 'mailrust-shell-v3';
var PAGES = 'mailrust-pages-v3';

// What any page needs to be shown. The styles' version comes with
// the URL, so we request them without it: the answer is the same file anyway.
var SHELL_FILES = [
  '/assets/geist.woff2',
  '/assets/geist-mono.woff2',
  '/static/icon-192.png',
  '/static/badge.png'
];

self.addEventListener('install', function (event) {
  // A new version of the script takes over at once, without waiting for tabs to close:
  // otherwise after an update notifications would go through the old code for another day.
  self.skipWaiting();

  // Data requests go to the network past this script. It is needed by the look
  // (cache) and by pages (a fallback copy when offline), while an email, a list and
  // an action have no reason to go through it, but the browser would wake it for every
  // such request, and after half a minute of idling the first click would wait
  // for the script to start. Not every browser can do this; where it cannot,
  // it works as before.
  if (event.addRoutes) {
    try {
      var bypass = event.addRoutes([{
        condition: {
          not: { or: [
            { requestMode: 'navigate' },
            { urlPattern: '/assets/*' },
            { urlPattern: '/static/*' }
          ] }
        },
        source: 'network'
      }]);
      if (bypass && bypass.catch) bypass.catch(function () {});
    } catch (e) { /* the condition was not understood: stay as we were */ }
  }
  event.waitUntil(
    caches.open(SHELL).then(function (cache) {
      // A miss here must not break installation: without some icons
      // the client works, without the worker it does not.
      return Promise.all(SHELL_FILES.map(function (url) {
        return cache.add(url).catch(function () {});
      }));
    })
  );
});

self.addEventListener('activate', function (event) {
  event.waitUntil(
    caches.keys().then(function (names) {
      // Caches of earlier versions are not needed: their content no longer matches
      // what the server serves.
      return Promise.all(names.map(function (name) {
        return (name !== SHELL && name !== PAGES) ? caches.delete(name) : null;
      }));
    }).then(function () {
      // The browser requests the page itself without waiting for this
      // script to start; we only take the ready answer.
      if (self.registration.navigationPreload) {
        return self.registration.navigationPreload.enable().catch(function () {});
      }
    }).then(function () {
      return self.clients.claim();
    })
  );
});

// Signing out of the mailbox erases everything saved: on a shared computer the next
// person must not pull someone else's emails out of the browser cache.
self.addEventListener('message', function (event) {
  if (event.data === 'mailrust-forget') {
    event.waitUntil(caches.keys().then(function (names) {
      return Promise.all(names.map(function (name) { return caches.delete(name); }));
    }));
  }
});

self.addEventListener('fetch', function (event) {
  var request = event.request;
  if (request.method !== 'GET') return;

  var url = new URL(request.url);
  if (url.origin !== self.location.origin) return;

  // The look: cache first, then network.
  //
  // ⚠️ Look up strictly by the full URL, together with `?v=<fingerprint>`. With
  // `ignoreSearch` the service worker served old styles FOREVER: the URL
  // changed with every build, yet it still found the previous entry and
  // returned it. For three days the design from two days earlier was shown, rightly
  // reported as "all broken": the broken thing was this flag.
  if (url.pathname.indexOf('/assets/') === 0 || url.pathname.indexOf('/static/') === 0) {
    event.respondWith(
      caches.match(request).then(function (hit) {
        return hit || fetch(request).then(function (response) {
          if (response && response.ok) {
            var copy = response.clone();
            caches.open(SHELL).then(function (cache) {
              // Earlier versions of the same file are thrown away: they will
              // never be needed again and only take space.
              cache.keys().then(function (keys) {
                keys.forEach(function (key) {
                  var old = new URL(key.url);
                  if (old.pathname === url.pathname && old.search !== url.search) {
                    cache.delete(key);
                  }
                });
              });
              cache.put(request, copy);
            });
          }
          return response;
        });
      })
    );
    return;
  }

  // Pages: network first. The cache is a fallback, not the source of truth.
  if (request.mode === 'navigate') {
    event.respondWith(
      // The answer the browser requested in advance; if there is none, we request it ourselves.
      Promise.resolve(event.preloadResponse).then(function (ready) {
        return ready || fetch(request);
      }).then(function (response) {
        // Only shown mail goes into the cache: the sign-in page and error answers
        // have no business there.
        if (response && response.ok && url.pathname.indexOf('/mail') === 0) {
          var copy = response.clone();
          caches.open(PAGES).then(function (cache) { cache.put(request, copy); });
        }
        return response;
      }).catch(function () {
        return caches.match(request, { ignoreSearch: false }).then(function (hit) {
          return hit ? withOfflineNotice(hit) : offlinePlain();
        });
      })
    );
  }
});

// Serves a saved page, honestly marked with its time and state.
function withOfflineNotice(response) {
  return response.text().then(function (html) {
    var saved = response.headers.get('date');
    var when = saved ? new Date(saved) : null;
    var stamp = when
      ? ('' + when.getHours()).padStart(2, '0') + ':' + ('' + when.getMinutes()).padStart(2, '0')
      : '';
    var notice = '<div class="offline" role="status">offline · showing the saved copy'
      + (stamp ? ' from ' + stamp : '') + '</div>';
    // The bar goes in as the first element of the body: it applies to the whole page,
    // not to some part of it.
    var patched = html.replace(/<body([^>]*)>/, '<body$1>' + notice);
    return new Response(patched, {
      status: 200,
      headers: { 'Content-Type': 'text/html; charset=utf-8' }
    });
  });
}

// Nothing saved at all: say so directly, without the layout.
function offlinePlain() {
  return new Response(
    '<!doctype html><meta charset="utf-8">'
      + '<style>body{margin:0;display:grid;place-items:center;height:100vh;'
      + 'background:#131519;color:#e8ecf2;font:14px system-ui}</style>'
      + '<p>Offline. This page has not been saved yet.</p>',
    { status: 503, headers: { 'Content-Type': 'text/html; charset=utf-8' } }
  );
}

self.addEventListener('push', function (event) {
  var data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch (e) {
    data = { title: 'mailrust' };
  }

  var title = data.title || 'mailrust';
  var options = {
    body: data.body || '',
    // The tag folds notifications about one email into one: a repeated
    // delivery must not multiply pop-ups.
    tag: data.tag || 'mailrust',
    data: { url: data.url || '/mail' },
    icon: '/static/icon-192.png',
    badge: '/static/badge.png'
  };

  event.waitUntil(self.registration.showNotification(title, options));
});

self.addEventListener('notificationclick', function (event) {
  event.notification.close();
  var target = (event.notification.data && event.notification.data.url) || '/mail';

  // If the mail is already open, take the person there instead of opening
  // a second identical tab.
  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then(function (list) {
      for (var i = 0; i < list.length; i++) {
        if (list[i].url.indexOf(self.registration.scope) === 0 && 'focus' in list[i]) {
          list[i].navigate(target);
          return list[i].focus();
        }
      }
      return self.clients.openWindow(target);
    })
  );
});
