// The library page's behaviour, once per page instead of once per card (WEB-5).
// Controls carry `data-act` (and `data-file`, `data-start`); the torrent is the
// nearest `data-ih`. One Datastar click handler on the page (CLICK in views.rs)
// asks `seedpipe.act` what a click means and runs the request, since only a
// Datastar expression can issue its `@get`/`@post` actions.
(() => {
  const HASH = /^[0-9a-f]{40}$/;
  const NUMBER = /^\d+$/;

  // Search text and queries alike: no case, no accents, any run of separators
  // (dots, dashes, underscores, brackets...) one space. A query matches when
  // every word in it does (WEB-8).
  // The letters NFD does not decompose fold as the server's api::fold maps
  // them, so a query matches the cards the API would find (a Rust test in
  // api.rs reads this table).
  const LETTERS = {ß: "ss", æ: "ae", œ: "oe", þ: "th", ð: "d", ø: "o", đ: "d", ħ: "h", ı: "i", ĳ: "ij", ĸ: "k", ŀ: "l", ł: "l", ŉ: "n", ŋ: "n", ŧ: "t", ſ: "s"};
  const KEPT = new RegExp(`[${Object.keys(LETTERS).join("")}]`, "gu");
  const fold = (text) =>
    (text || "")
      .normalize("NFD")
      .replace(/\p{M}+/gu, "")
      .toLowerCase()
      .replace(KEPT, (letter) => LETTERS[letter])
      .replace(/[^\p{L}\p{N}]+/gu, " ")
      .trim();

  // The page's few messages of its own, in the page's language (the server
  // translates the rest of a Russian page, html lang="ru").
  const RU = document.documentElement.lang === "ru";
  const russianPlural = (n, one, few, many) =>
    n % 10 === 1 && n % 100 !== 11 ? one : n % 10 >= 2 && n % 10 <= 4 && (n % 100 < 12 || n % 100 > 14) ? few : many;
  const said = {
    playlist: RU ? "Ссылка на плейлист скопирована." : "Playlist link copied.",
    stream: RU ? "Ссылка на поток скопирована." : "Stream link copied.",
    magnet: RU ? "Magnet-ссылка скопирована." : "Magnet link copied.",
  };
  const shownOf = (shown, total) =>
    RU
      ? `${shown} из ${total} ${russianPlural(total, "торрента", "торрентов", "торрентов")}`
      : `${shown} of ${total} torrent${total === 1 ? "" : "s"}`;

  // Copy `text` (a string or a promise of one). On a plain-HTTP LAN address
  // the page has no clipboard API, so a hidden field next to `el` (inside an
  // open modal, which makes the rest of the page inert) is copied instead.
  const copy = (text, el) => {
    const legacy = (value) => {
      const field = document.createElement("textarea");
      field.value = value;
      field.setAttribute("readonly", "");
      field.style.position = "fixed";
      field.style.opacity = "0";
      el.parentElement.append(field);
      field.focus();
      field.select();
      let ok = false;
      try {
        ok = document.execCommand("copy");
      } catch (e) {}
      field.remove();
      el.focus();
      return ok;
    };
    const clip = window.isSecureContext && navigator.clipboard;
    if (typeof text === "string") {
      return clip
        ? navigator.clipboard.writeText(text).then(() => true, () => legacy(text))
        : Promise.resolve(legacy(text));
    }
    if (!clip) return Promise.resolve(false);
    // ClipboardItem takes a promise, so Safari keeps the click's permission
    // while the text is fetched; writeText is the fallback.
    const write = window.ClipboardItem && navigator.clipboard.write
      ? navigator.clipboard
          .write([new ClipboardItem({ "text/plain": text.then((t) => new Blob([t], { type: "text/plain" })) })])
          .catch(() => text.then((t) => navigator.clipboard.writeText(t)))
      : text.then((t) => navigator.clipboard.writeText(t));
    return write.then(() => true, () => false);
  };

  // A fresh playback link as text, or a rejection.
  const link = (url) =>
    fetch(url, { cache: "no-store" }).then((r) =>
      r.ok && !r.redirected && (r.headers.get("content-type") || "").startsWith("text/plain")
        ? r.text()
        : Promise.reject(r.status),
    );

  window.seedpipe = {
    fold,
    copy,

    // What a click on a `data-act` control asks for: `{method, url, dialog}`
    // for a request (`dialog`: it opens the torrent dialog), or `{copy,
    // said, fallback}` for a copy whose failure opens `fallback` instead.
    // `inDialog`: report in the dialog, which covers the page's toast.
    act(evt) {
      const button = evt.target.closest("[data-act]");
      // A card's torrent is in its id (`torrent-{hash}`), elsewhere in data-ih.
      const holder = button?.closest("[data-ih], li[id^='torrent-']");
      const ih = holder?.dataset.ih || holder?.id.slice(8);
      if (!button || !HASH.test(ih || "")) return null;
      const file = NUMBER.test(button.dataset.file || "") ? button.dataset.file : null;
      const start = NUMBER.test(button.dataset.start || "") ? button.dataset.start : null;
      const base = `/ui/torrents/${ih}`;
      const query = file === null ? "" : `?file=${file}`;
      const inDialog = !!button.closest("dialog");
      const request = (method, url, dialog) => ({ method, url, dialog, inDialog });
      switch (button.dataset.act) {
        case "play":
          return request("post", `${base}/playback${query}${start ? `&start_ms=${start}` : ""}`, true);
        case "reopen":
          return request("post", `${base}/playback${query}&reopen=true`, true);
        case "playlist":
          return request("post", `${base}/playback`, true);
        case "files":
          return request("get", `${base}/files`, true);
        case "edit":
          return request("get", `${base}/edit`, true);
        case "remove":
          return request("get", `${base}/remove`, true);
        case "forget":
          return file === null ? null : request("post", `${base}/resume${query}`, false);
        case "dismiss":
          return file === null ? null : request("post", `${base}/resume${query}&from=continue`, false);
        case "stop":
          // The row goes away; keep focus somewhere sensible.
          document.getElementById("library-heading")?.focus();
          return file === null ? null : request("delete", `${base}/prebuffer${query}`, false);
        case "link":
          return {
            copy: copy(link(`${base}/link${query}`), button),
            said: file === null ? said.playlist : said.stream,
            fallback: request("post", `${base}/playback${query}`, true),
            inDialog,
          };
        case "magnet":
          return {
            // `data-magnet` holds what follows the info hash.
            copy: copy(`magnet:?xt=urn:btih:${ih}${button.closest("[data-magnet]")?.dataset.magnet || ""}`, button),
            said: said.magnet,
            fallback: request("get", `${base}/magnet`, true),
            inDialog,
          };
      }
      return null;
    },

    // Show the cards that match the search and category, and say how many.
    filter(search, category) {
      const words = fold(search).split(" ").filter(Boolean);
      let shown = 0;
      let total = 0;
      for (const card of document.querySelectorAll("#library li[data-search]")) {
        total += 1;
        const text = `${fold(card.dataset.search)} ${card.id.slice(8)}`;
        const hide =
          (category !== "" && category !== card.dataset.category) ||
          !words.every((word) => text.includes(word));
        card.hidden = hide;
        if (!hide) shown += 1;
      }
      const summary = document.getElementById("library-summary");
      if (summary) {
        summary.textContent =
          words.length || category !== ""
            ? shownOf(shown, total)
            : summary.dataset.all;
      }
    },
  };

  // A card's menu is filled from the page's #card-menu when it opens, with
  // the card's own links. Its list is not morphed (data-ignore-morph) and
  // its open state is kept (data-preserve-attr), so updates to the card
  // leave an open menu alone but still rename its button.
  addEventListener(
    "toggle",
    (evt) => {
      const menu = evt.target;
      const card = menu.closest?.("li[id^='torrent-']");
      const list = menu.querySelector?.(".dropdown-content");
      const items = document.getElementById("card-menu");
      if (!menu.open || !card || !list || !items) return;
      list.replaceChildren(items.content.cloneNode(true));
      const description = list.querySelector("[data-menu='description']");
      if (card.dataset.description) description.firstElementChild.href = card.dataset.description;
      else description.remove();
      list.querySelector("[data-menu='debug'] a").href = `/ui/torrents/${card.id.slice(8)}/debug`;
    },
    true,
  );
  // Clicks outside an open menu and Escape close it: the page's
  // data-on:click__window and data-on:keydown__window (index.html).
})();
