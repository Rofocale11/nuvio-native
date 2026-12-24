// The library page's behaviour, once per page instead of once per card (WEB-5).
// Controls carry `data-act` (and `data-file`, `data-start`); the torrent is the
// nearest `data-ih`. One Datastar click handler on the page (CLICK in views.rs)
// asks `seedpipe.act` what a click means and runs the request, since only a
// Datastar expression can issue its `@get`/`@post` actions.
(() => {
  const HASH = /^[0-9a-f]{40}$/;
  const NUMBER = /^\d+$/;

  // Search text and queries alike, by the rule of the server's api::fold (the
  // cases in testdata/search_fold.txt): no case, no accents on Latin and Greek
  // letters, ё as е (й, ї and ў stay), any run of separators (dots, dashes,
  // underscores, brackets...) one space. A query matches when every word in it
  // does (WEB-8).
  // The letters NFD does not decompose fold as api::fold maps them (a Rust
  // test in api.rs reads this table).
  const LETTERS = {ß: "ss", æ: "ae", œ: "oe", þ: "th", ð: "d", ø: "o", đ: "d", ħ: "h", ı: "i", ĳ: "ij", ĸ: "k", ŀ: "l", ł: "l", ŉ: "n", ŋ: "n", ŧ: "t", ſ: "s", ς: "σ"};
  const KEPT = new RegExp(`[${Object.keys(LETTERS).join("")}]`, "gu");
  // The Latin and Greek letters whose accents NFD splits off.
  const ACCENTED = /[\u00c0-\u024f\u0386-\u03ce\u1e00-\u1eff]/;
  const MARKS = /[\u0300-\u036f]/g;
  const WORD = /[\p{Alphabetic}\p{N}]/u;
  // A Cyrillic letter and the combining mark that make a letter of their own.
  const JOINED = {"и\u0306": "й", "у\u0306": "ў", "і\u0308": "ї"};
  const fold = (text) => {
    let out = "";
    let gap = false;
    for (const c of text || "") {
      if (c >= "\u0300" && c <= "\u036f") {
        const joined = !gap && JOINED[out.slice(-1) + c];
        if (joined) out = out.slice(0, -1) + joined;
        continue;
      }
      if (!WORD.test(c)) {
        gap = true;
        continue;
      }
      if (gap && out) out += " ";
      gap = false;
      out += (ACCENTED.test(c) ? c.normalize("NFD").replace(MARKS, "") : c)
        .toLowerCase()
        .replace(KEPT, (letter) => LETTERS[letter])
        .replace("ё", "е");
    }
    return out;
  };

  // Keep the catalogs as JSON for the locale coverage test.
  const catalogs = {
    "en": {
      "playlist": "Playlist link copied.",
      "stream": "Stream link copied.",
      "magnet": "Magnet link copied.",
      "one": "{shown} of {total} torrent",
      "other": "{shown} of {total} torrents"
    },
    "ru": {
      "playlist": "Ссылка на плейлист скопирована.",
      "stream": "Ссылка на поток скопирована.",
      "magnet": "Магнет-ссылка скопирована.",
      "one": "{shown} из {total} торрента",
      "other": "{shown} из {total} торрентов"
    },
    "uk": {
      "playlist": "Посилання на список відтворення скопійовано.",
      "stream": "Посилання на потік скопійовано.",
      "magnet": "Magnet-посилання скопійовано.",
      "other": "Показано {shown} з {total}"
    },
    "be": {
      "playlist": "Спасылка на спіс прайгравання скапіявана.",
      "stream": "Спасылка на паток скапіявана.",
      "magnet": "Magnet-спасылка скапіявана.",
      "other": "Паказана {shown} з {total}"
    },
    "fr": {
      "playlist": "Lien de la liste de lecture copié.",
      "stream": "Lien du flux copié.",
      "magnet": "Lien magnet copié.",
      "one": "{shown} sur {total} torrent",
      "other": "{shown} sur {total} torrents"
    },
    "zh-Hans": {
      "playlist": "已复制播放列表链接。",
      "stream": "已复制流媒体链接。",
      "magnet": "已复制磁力链接。",
      "other": "显示 {shown} 个，共 {total} 个种子"
    }
  };
  const locale = document.documentElement.lang;
  const said = catalogs[locale] || catalogs.en;
  const plurals = new Intl.PluralRules(locale || "en");
  const shownOf = (shown, total) =>
    (said[plurals.select(total)] || said.other).replace("{shown}", shown).replace("{total}", total);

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
        case "keep":
          // A temporary torrent's magnet link added again, which keeps it.
          return request("post", `${base}/keep`, false);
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

    // The info hashes of the torrents that match the search and category.
    shown: () =>
      [...document.querySelectorAll("#library li[data-search]:not([hidden])")].map((card) => card.id.slice(8)),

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
      // One torrent has Remove in its menu.
      const removeAll = document.getElementById("remove-all");
      if (removeAll) {
        removeAll.hidden = shown < 2;
        document.getElementById("remove-all-count").textContent = shown;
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
      // Keep only for a temporary torrent (added from Lampa without keeping).
      if (!("temporary" in card.dataset)) list.querySelector("[data-menu='keep']").remove();
      list.querySelector("[data-menu='debug'] a").href = `/ui/torrents/${card.id.slice(8)}/debug`;
    },
    true,
  );
  // Clicks outside an open menu and Escape close it: the page's
  // data-on:click__window and data-on:keydown__window (index.html).
})();
