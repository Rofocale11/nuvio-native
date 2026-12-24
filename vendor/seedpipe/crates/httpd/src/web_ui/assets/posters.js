// Posters where TMDB is blocked: the same image from a mirror of TMDB's files.
// A blocked host often hangs rather than fails, so the first TMDB poster of a
// page is probed with a short limit. Only when TMDB does not answer and the
// mirror does, TMDB's posters on the page move to the mirror, and so do those
// of pages opened in the next hour (then TMDB is tried again).
(() => {
  const TMDB = /^https?:\/\/image\.tmdb\.org\/(?=t\/p\/)/i;
  const MIRROR = "https://imagetmdb.com/";
  const LIMIT_MS = 5000;
  const KEEP_MS = 60 * 60 * 1000;
  const KEY = "seedpipe-tmdb-blocked";

  const remembered = () => {
    try {
      const age = Date.now() - Number(localStorage.getItem(KEY) || 0);
      return age >= 0 && age < KEEP_MS;
    } catch {
      return false;
    }
  };
  // Posters that loaded from neither host; after a few, the network is down.
  const failed = new Set();
  const MAX_FAILED = 3;
  // "unknown", "probing", "open" or "blocked".
  let state = remembered() ? "blocked" : "unknown";

  // Whether the image at `url` loads, given `ms` at most.
  const loads = (url, ms) =>
    new Promise((done) => {
      const image = new Image();
      const finish = (ok) => {
        clearTimeout(timer);
        image.onload = image.onerror = null;
        if (!ok) image.src = "data:,";
        done(ok);
      };
      const timer = setTimeout(() => finish(false), ms);
      image.referrerPolicy = "no-referrer";
      image.onload = () => finish(true);
      image.onerror = () => finish(false);
      image.src = url;
    });

  const probe = async (url) => {
    state = "probing";
    if (await loads(url, LIMIT_MS)) {
      state = "open";
      return;
    }
    // Neither answers: offline, or no such image. Another poster may tell.
    if (!(await loads(url.replace(TMDB, MIRROR), 2 * LIMIT_MS))) {
      failed.add(url);
      state = "unknown";
      document.querySelectorAll("img").forEach(check);
      return;
    }
    state = "blocked";
    try {
      localStorage.setItem(KEY, String(Date.now()));
    } catch {
      // Private mode: this page only.
    }
    document.querySelectorAll("img").forEach(check);
  };

  const check = (image) => {
    const url = image.getAttribute("src") || "";
    if (!TMDB.test(url)) return;
    if (state === "blocked") image.src = url.replace(TMDB, MIRROR);
    else if (state === "unknown" && failed.size < MAX_FAILED && !failed.has(url)) probe(url);
  };

  // The page's updates add cards and set their addresses again.
  new MutationObserver((changes) => {
    for (const { type, target, addedNodes } of changes) {
      if (type === "attributes") {
        if (target.localName === "img") check(target);
        continue;
      }
      for (const node of addedNodes) {
        if (node.localName === "img") check(node);
        else node.querySelectorAll?.("img").forEach(check);
      }
    }
  }).observe(document.documentElement, { subtree: true, childList: true, attributes: true, attributeFilter: ["src"] });
  document.querySelectorAll("img").forEach(check);
})();
