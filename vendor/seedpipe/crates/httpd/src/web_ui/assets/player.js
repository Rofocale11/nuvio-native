/* One movie timeline for direct media and Seedpipe's private HLS sessions. */
(() => {
  const page = document.querySelector("[data-movie-player]");
  if (!page) return;

  const select = (name) => page.querySelector(`[data-${name}]`);
  const stage = select("stage");
  const media = stage.querySelector("video, audio");
  const controls = select("controls");
  const seek = select("seek");
  const audio = select("audio");
  const subtitles = select("subtitles");
  const audioMenu = select("audio-menu");
  const captionMenu = select("caption-menu");
  const settings = select("settings");
  const volume = select("volume");
  const volumeOption = select("volume-option");
  const narrow = matchMedia("(max-width: 550px)");
  const menus = [audioMenu, captionMenu, settings];
  const gesture = select("gesture");
  const statsPanel = select("torrent-stats");
  const infoPanel = select("media-info");
  const statsToggle = select("show-stats");
  const infoToggle = select("show-info");
  const formatCount = new Intl.NumberFormat(document.documentElement.lang || "en");
  const formatSize = new Intl.NumberFormat(document.documentElement.lang || "en", { maximumFractionDigits: 1 });
  const skipText = new Intl.NumberFormat(document.documentElement.lang || "en", {
    style: "unit", unit: "second", unitDisplay: "narrow", signDisplay: "always",
  });
  const status = select("player-status");
  const next = page.dataset.next;
  const route = page.dataset.playerRoute;
  const hls = Boolean(page.dataset.hlsStart);
  const usesHls = hls && window.Hls?.isSupported();
  const nativeHls = hls && !usesHls && Boolean(media.canPlayType("application/vnd.apple.mpegurl"));
  const sidecars = [...media.querySelectorAll("track[data-sidecar]")];
  const cueTimes = new WeakMap();
  const embeddedCues = new Map();
  const languageNames = typeof Intl.DisplayNames === "function" ?
    new Intl.DisplayNames([document.documentElement.lang || "en"], { type: "language", fallback: "none" }) : null;

  // Keep the catalogs as JSON for the locale coverage test.
  const catalogs = {
    "ru": {
      "Play": "Смотреть",
      "Pause": "Пауза",
      "Retry": "Повторить",
      "Replay": "Смотреть сначала",
      "Mute": "Выключить звук",
      "Unmute": "Включить звук",
      "Subtitles": "Субтитры",
      "Fullscreen": "Полноэкранный режим",
      "Exit fullscreen": "Выйти из полноэкранного режима",
      "Loading…": "Загрузка…",
      "Preparing playback…": "Подготовка воспроизведения…",
      "Browser playback stopped. Try again or open the original stream.": "Воспроизведение остановлено. Повторите попытку или откройте исходный поток.",
      "This browser cannot decode the video codec on this device.": "Браузер не поддерживает видеокодек на этом устройстве.",
      "This browser cannot play HLS. Open the original stream in an app.": "Браузер не поддерживает HLS. Откройте исходный поток в приложении.",
      "Too many active browser streams. Close one and retry.": "Слишком много потоков. Закройте один и повторите попытку.",
      "Could not start browser playback.": "Не удалось запустить воспроизведение.",
      "The browser playback session expired.": "Срок действия сеанса истёк.",
      "This file requires H.264 or HEVC video and a supported audio track.": "Для этого файла требуется видео H.264 или HEVC и поддерживаемая звуковая дорожка.",
      "This file could not seek to the requested position.": "Не удалось перейти к выбранной позиции.",
      "Conversion stopped. Try again or open the original stream.": "Преобразование остановлено. Повторите попытку или откройте исходный поток.",
      "forced": "принудительно",
      "Track": "Дорожка",
      "Video": "Видео",
      "Audio": "Звук",
      "Selected": "Выбрано",
      "Direct": "Напрямую",
      "HLS · video passthrough": "HLS · видео без перекодирования",
      "Torrent statistics unavailable.": "Статистика торрента недоступна.",
      "Reading media tracks…": "Чтение дорожек…",
      "Track details unavailable.": "Сведения о дорожках недоступны.",
      "The next file starts in 5 seconds.": "Следующий файл начнётся через 5 секунд.",
      "Cancel": "Отмена"
    },
    "uk": {
      "Play": "Відтворити",
      "Pause": "Пауза",
      "Retry": "Повторити",
      "Replay": "З початку",
      "Mute": "Вимкнути звук",
      "Unmute": "Увімкнути звук",
      "Subtitles": "Субтитри",
      "Fullscreen": "На весь екран",
      "Exit fullscreen": "Вийти з повноекранного режиму",
      "Loading…": "Завантаження…",
      "Preparing playback…": "Підготовка до відтворення…",
      "Browser playback stopped. Try again or open the original stream.": "Відтворення в браузері зупинилося. Повторіть спробу або відкрийте оригінальний потік.",
      "This browser cannot decode the video codec on this device.": "Браузер не підтримує цей відеокодек на цьому пристрої.",
      "This browser cannot play HLS. Open the original stream in an app.": "Браузер не підтримує HLS. Відкрийте оригінальний потік у застосунку.",
      "Too many active browser streams. Close one and retry.": "Забагато активних потоків у браузері. Закрийте один і повторіть спробу.",
      "Could not start browser playback.": "Не вдалося почати відтворення в браузері.",
      "The browser playback session expired.": "Сеанс відтворення в браузері завершився.",
      "This file requires H.264 or HEVC video and a supported audio track.": "Для цього файлу потрібні відео H.264 або HEVC і підтримувана звукова доріжка.",
      "This file could not seek to the requested position.": "Не вдалося перейти до вибраної позиції.",
      "Conversion stopped. Try again or open the original stream.": "Перетворення зупинилося. Повторіть спробу або відкрийте оригінальний потік.",
      "forced": "примусово",
      "Track": "Доріжка",
      "Video": "Відео",
      "Audio": "Звук",
      "Selected": "Вибрано",
      "Direct": "Напряму",
      "HLS · video passthrough": "HLS · відео без перекодування",
      "Torrent statistics unavailable.": "Статистика торента недоступна.",
      "Reading media tracks…": "Читання медіадоріжок…",
      "Track details unavailable.": "Відомості про доріжки недоступні.",
      "The next file starts in 5 seconds.": "Наступний файл почне відтворюватися за 5 секунд.",
      "Cancel": "Скасувати"
    },
    "be": {
      "Play": "Прайграць",
      "Pause": "Паўза",
      "Retry": "Паўтарыць",
      "Replay": "З пачатку",
      "Mute": "Выключыць гук",
      "Unmute": "Уключыць гук",
      "Subtitles": "Субцітры",
      "Fullscreen": "На ўвесь экран",
      "Exit fullscreen": "Выйсці з поўнаэкраннага рэжыму",
      "Loading…": "Загрузка…",
      "Preparing playback…": "Падрыхтоўка да прайгравання…",
      "Browser playback stopped. Try again or open the original stream.": "Прайграванне ў браўзеры спынілася. Паўтарыце спробу або адкрыйце зыходны паток.",
      "This browser cannot decode the video codec on this device.": "Браўзер не падтрымлівае гэты відэакодэк на гэтай прыладзе.",
      "This browser cannot play HLS. Open the original stream in an app.": "Браўзер не падтрымлівае HLS. Адкрыйце зыходны паток у праграме.",
      "Too many active browser streams. Close one and retry.": "Зашмат актыўных патокаў у браўзеры. Закрыйце адзін і паўтарыце спробу.",
      "Could not start browser playback.": "Не ўдалося пачаць прайграванне ў браўзеры.",
      "The browser playback session expired.": "Сеанс прайгравання ў браўзеры скончыўся.",
      "This file requires H.264 or HEVC video and a supported audio track.": "Для гэтага файла патрэбны відэа H.264 або HEVC і гукавая дарожка, якая падтрымліваецца.",
      "This file could not seek to the requested position.": "Не ўдалося перайсці да абранай пазіцыі.",
      "Conversion stopped. Try again or open the original stream.": "Пераўтварэнне спынілася. Паўтарыце спробу або адкрыйце зыходны паток.",
      "forced": "прымусова",
      "Track": "Дарожка",
      "Video": "Відэа",
      "Audio": "Гук",
      "Selected": "Абрана",
      "Direct": "Наўпрост",
      "HLS · video passthrough": "HLS · відэа без перакадзіравання",
      "Torrent statistics unavailable.": "Статыстыка торэнта недаступная.",
      "Reading media tracks…": "Чытанне медыядарожак…",
      "Track details unavailable.": "Звесткі пра дарожкі недаступныя.",
      "The next file starts in 5 seconds.": "Прайграванне наступнага файла пачнецца праз 5 секунд.",
      "Cancel": "Скасаваць"
    },
    "fr": {
      "Play": "Lire",
      "Pause": "Pause",
      "Retry": "Réessayer",
      "Replay": "Relire",
      "Mute": "Couper le son",
      "Unmute": "Rétablir le son",
      "Subtitles": "Sous-titres",
      "Fullscreen": "Plein écran",
      "Exit fullscreen": "Quitter le plein écran",
      "Loading…": "Chargement…",
      "Preparing playback…": "Préparation de la lecture…",
      "Browser playback stopped. Try again or open the original stream.": "Lecture interrompue. Réessayez ou ouvrez le flux d’origine.",
      "This browser cannot decode the video codec on this device.": "Ce navigateur ne prend pas en charge ce codec vidéo sur cet appareil.",
      "This browser cannot play HLS. Open the original stream in an app.": "Ce navigateur ne lit pas le HLS. Ouvrez le flux d’origine dans une application.",
      "Too many active browser streams. Close one and retry.": "Trop de flux actifs. Fermez-en un et réessayez.",
      "Could not start browser playback.": "Impossible de lancer la lecture dans le navigateur.",
      "The browser playback session expired.": "La session de lecture a expiré.",
      "This file requires H.264 or HEVC video and a supported audio track.": "Ce fichier nécessite une vidéo H.264 ou HEVC et une piste audio compatible.",
      "This file could not seek to the requested position.": "Impossible d’atteindre la position demandée.",
      "Conversion stopped. Try again or open the original stream.": "Conversion interrompue. Réessayez ou ouvrez le flux d’origine.",
      "forced": "forcés",
      "Track": "Piste",
      "Video": "Vidéo",
      "Audio": "Audio",
      "Selected": "Sélectionnée",
      "Direct": "Direct",
      "HLS · video passthrough": "HLS · vidéo sans réencodage",
      "Torrent statistics unavailable.": "Statistiques du torrent indisponibles.",
      "Reading media tracks…": "Lecture des pistes…",
      "Track details unavailable.": "Détails des pistes indisponibles.",
      "The next file starts in 5 seconds.": "Le fichier suivant démarre dans 5 secondes.",
      "Cancel": "Annuler"
    },
    "zh-Hans": {
      "Play": "播放",
      "Pause": "暂停",
      "Retry": "重试",
      "Replay": "重新播放",
      "Mute": "静音",
      "Unmute": "取消静音",
      "Subtitles": "字幕",
      "Fullscreen": "全屏",
      "Exit fullscreen": "退出全屏",
      "Loading…": "加载中…",
      "Preparing playback…": "正在准备播放…",
      "Browser playback stopped. Try again or open the original stream.": "浏览器播放已停止。请重试或打开原始流。",
      "This browser cannot decode the video codec on this device.": "此设备上的浏览器无法解码该视频。",
      "This browser cannot play HLS. Open the original stream in an app.": "浏览器不支持 HLS。请在应用中打开原始流。",
      "Too many active browser streams. Close one and retry.": "浏览器中的活动流过多。请关闭一个后重试。",
      "Could not start browser playback.": "无法在浏览器中开始播放。",
      "The browser playback session expired.": "播放会话已过期。",
      "This file requires H.264 or HEVC video and a supported audio track.": "此文件需要 H.264 或 HEVC 视频以及受支持的音轨。",
      "This file could not seek to the requested position.": "无法跳转至指定位置。",
      "Conversion stopped. Try again or open the original stream.": "转换已停止。请重试或打开原始流。",
      "forced": "强制",
      "Track": "轨道",
      "Video": "视频",
      "Audio": "音频",
      "Selected": "已选择",
      "Direct": "直接播放",
      "HLS · video passthrough": "HLS · 视频直通",
      "Torrent statistics unavailable.": "无法获取种子统计信息。",
      "Reading media tracks…": "正在读取媒体轨道…",
      "Track details unavailable.": "无法获取轨道详情。",
      "The next file starts in 5 seconds.": "将在 5 秒后播放下一个文件。",
      "Cancel": "取消"
    }
  };
  const messages = catalogs[document.documentElement.lang];
  const t = (message) => messages?.[message] || message;

  let stream;
  let session;
  let epoch = 0;
  let ready = false;
  let played = false;
  let scrubbing = false;
  let desired = Number(page.dataset.startMs) / 1000;
  let actualStart = 0;
  let mediaOrigin = 0;
  let duration = 0;
  // HLS keeps playing across sessions; Play all starts each file on arrival.
  let keepPlaying = hls || "playAll" in page.dataset;
  let idleTimer;
  let pauseTimer;
  let statusPoll;
  let trackListLoaded = false;
  let mediaTracks = [];
  let videoResolution = "";
  let trackStatus = "";
  let statsRequest;
  let subtitleRequest;
  let touchSeek = false;
  let lastTap;
  let centerClick;
  let gestureTimer;
  let skipTotal = 0;
  let lastAudibleVolume = media.volume;
  let selectedAudio = "";
  let previousSubtitle = "";
  let embeddedTrack;
  let renderedCues = new Set();
  let nextTimer;
  let countdown;

  function iconButton(control, icon, label) {
    const button = select(control);
    const text = t(label);
    button.querySelector("use").setAttribute("href", `#i-${icon}`);
    button.setAttribute("aria-label", text);
    button.title = text;
  }

  function timeText(seconds) {
    const total = Math.max(0, Math.floor(seconds || 0));
    const h = Math.floor(total / 3600);
    const m = Math.floor(total / 60) % 60;
    const s = String(total % 60).padStart(2, "0");
    return h ? `${h}:${String(m).padStart(2, "0")}:${s}` : `${m}:${s}`;
  }

  function bytes(size) {
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let unit = 0;
    while (size >= 1024 && unit < units.length - 1) {
      size /= 1024;
      ++unit;
    }
    return `${formatSize.format(size)} ${units[unit]}`;
  }

  async function refreshStats() {
    if (statsPanel.hidden || document.hidden || statsRequest) return;
    const controller = new AbortController();
    statsRequest = controller;
    const message = select("stats-status");
    const values = select("stats-values");
    try {
      const response = await fetch(`${route}/stats`, { cache: "no-store", signal: controller.signal });
      if (!response.ok || response.redirected) throw new Error();
      const stats = await response.json();
      if (controller.signal.aborted) return;
      const fields = {
        download_bytes_per_sec: `${bytes(stats.download_bytes_per_sec)}/s`,
        upload_bytes_per_sec: `${bytes(stats.upload_bytes_per_sec)}/s`,
        connected_seeders: formatCount.format(stats.connected_seeders),
        peers: formatCount.format(stats.peers),
        file_size: bytes(stats.file_size),
        torrent_size: bytes(stats.torrent_size),
        bytes_received: bytes(stats.bytes_received),
        pieces_resident: `${formatCount.format(stats.pieces_resident)} / ${formatCount.format(stats.pieces_total)}`,
      };
      for (const cell of values.querySelectorAll("[data-stat]")) cell.textContent = fields[cell.dataset.stat];
      message.hidden = true;
      values.hidden = false;
    } catch {
      if (!controller.signal.aborted) {
        message.textContent = t("Torrent statistics unavailable.");
        message.hidden = false;
        values.hidden = true;
      }
    } finally {
      if (statsRequest === controller) statsRequest = undefined;
    }
  }

  // Media details come from the browser and the same container probe as the
  // track menus. A direct source still supplies format, duration and resolution.
  function renderMediaInfo() {
    if (infoPanel.hidden) return;
    select("info-format").textContent = page.dataset.container || "–";
    select("info-duration").textContent = duration ? timeText(duration) : "–";
    select("info-video").hidden = !videoResolution;
    select("info-resolution").textContent = videoResolution;
    select("info-transport").textContent = t(hls ? "HLS · video passthrough" : "Direct");
    const trackMessage = select("track-status");
    trackMessage.hidden = !trackStatus;
    trackMessage.textContent = t(trackStatus);
    const list = select("info-tracks");
    const names = { video: "Video", audio: "Audio", subtitle: "Subtitles" };
    const codecs = {
      "V_MPEG4/ISO/AVC": "H.264", "V_MPEGH/ISO/HEVC": "HEVC", V_AV1: "AV1",
      V_VP8: "VP8", V_VP9: "VP9", A_AC3: "AC-3", A_EAC3: "E-AC-3", A_DTS: "DTS",
      A_OPUS: "Opus", A_FLAC: "FLAC", "S_TEXT/UTF8": "SubRip", "S_TEXT/ASS": "ASS",
      "S_TEXT/SSA": "SSA", "S_TEXT/WEBVTT": "WebVTT", S_HDMV_PGS: "PGS",
    };
    list.replaceChildren(...mediaTracks.map((track, i) => {
      const item = document.createElement("li");
      const sourceCodec = track.codec.startsWith("A_AAC") ? "AAC" : codecs[track.codec] || track.codec;
      const details = [t(names[track.kind]), sourceCodec];
      if (track.kind !== "video") details.push(trackLabel(track, i + 1));
      if (hls && track.kind === "audio" && track.id === selectedAudio) {
        if (sourceCodec !== "AAC") details.push("→ AAC");
        details.push(t("Selected"));
      }
      item.textContent = details.join(" · ");
      return item;
    }));
    list.hidden = mediaTracks.length === 0;
  }

  function panelPreference(toggle, panel, key, update) {
    const storageKey = `seedpipe.player.${key}`;
    try { toggle.checked = localStorage.getItem(storageKey) === "1"; } catch { /* Optional. */ }
    panel.hidden = !toggle.checked;
    toggle.addEventListener("change", () => {
      try { localStorage.setItem(storageKey, toggle.checked ? "1" : "0"); } catch { /* Optional. */ }
      panel.hidden = !toggle.checked;
      update();
    });
  }

  function toMovie(seconds) {
    return Math.max(0, actualStart + seconds - mediaOrigin);
  }

  function toMedia(seconds) {
    return seconds - actualStart + mediaOrigin;
  }

  function position() {
    const seconds = ready ? toMovie(media.currentTime) : desired;
    return duration > 0 ? Math.min(duration, seconds) : seconds;
  }

  function redraw() {
    const seconds = position();
    if (!scrubbing) {
      seek.value = seconds;
      seek.setAttribute("aria-valuetext", timeText(seconds));
      select("time").textContent = timeText(seconds);
    }
    const ranges = [];
    if (duration > 0) {
      const percent = (s) => Math.min(100, Math.max(0, 100 * s / duration));
      for (let i = 0; i < media.buffered.length; ++i) {
        const bar = document.createElement("span");
        const from = percent(toMovie(media.buffered.start(i)));
        const to = percent(toMovie(media.buffered.end(i)));
        bar.style.left = `${from}%`;
        bar.style.width = `${to - from}%`;
        ranges.push(bar);
      }
      const playedBar = document.createElement("span");
      playedBar.className = "movie-progress";
      playedBar.style.width = `${percent(seconds)}%`;
      ranges.push(playedBar);
    }
    select("buffer").replaceChildren(...ranges);
  }

  function setDuration(value) {
    duration = Number.isFinite(value) && value > 0 ? value : 0;
    seek.max = duration;
    seek.disabled = !duration;
    select("duration").textContent = duration ? timeText(duration) : "–";
    renderMediaInfo();
    redraw();
  }

  function report(ended = false, keepalive = false) {
    if (!played) return;
    return fetch(`${route}/position`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        position_ms: Math.round(1000 * (ended && duration ? duration : position())),
        duration_ms: duration ? Math.round(1000 * duration) : null,
      }),
      keepalive,
    }).catch(() => {});
  }

  function setRate() {
    if (!session) return;
    return fetch(`${session}/rate`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ percent: Math.round(100 * media.defaultPlaybackRate) }),
    }).catch(() => {});
  }

  function close(url) {
    if (url) return fetch(url, { method: "DELETE", keepalive: true }).catch(() => {});
  }

  function detach() {
    clearTimeout(pauseTimer);
    subtitleRequest?.abort();
    const url = session;
    session = undefined;
    ready = false;
    played = false;
    stream?.destroy();
    stream = undefined;
    media.removeAttribute("src");
    media.load();
    return close(url);
  }

  function showError(message, request = epoch) {
    if (request !== epoch) return;
    desired = position();
    void report();
    ++epoch;
    void detach();
    status.textContent = t(message);
    iconButton("play", "again", "Retry");
    keepPlaying = false;
  }

  function playable(request) {
    if (request !== epoch || ready || media.readyState < 2) return;
    if (nativeHls && media.seekable.length) mediaOrigin = media.seekable.start(0);
    ready = true;
    if (!hls) setDuration(media.duration);
    const target = Math.max(mediaOrigin, toMedia(desired));
    if (target > mediaOrigin && (!hls || (media.seekable.length &&
      target < media.seekable.end(media.seekable.length - 1)))) media.currentTime = target;
    status.textContent = "";
    iconButton("play", "play", "Play");
    setSubtitle();
    if (keepPlaying) void media.play().catch(() => {});
  }

  function attach(url, request) {
    const onReady = () => playable(request);
    media.addEventListener("canplay", onReady, { once: true });
    if (usesHls) {
      stream = new Hls({ startPosition: 0, enableWorker: false });
      stream.on(Hls.Events.ERROR, (_event, data) => {
        if (!data.fatal) return;
        const codec = data.details === Hls.ErrorDetails.BUFFER_ADD_CODEC_ERROR ||
          data.details === Hls.ErrorDetails.MANIFEST_INCOMPATIBLE_CODECS_ERROR;
        showError(codec ? "This browser cannot decode the video codec on this device." :
          "Browser playback stopped. Try again or open the original stream.", request);
      });
      stream.loadSource(url);
      stream.attachMedia(media);
    } else {
      media.preload = "auto";
      media.src = url;
      media.load();
    }
  }

  async function open(seconds, autoplay = keepPlaying) {
    cancelNext();
    void report();
    const request = ++epoch;
    desired = Math.max(0, seconds);
    keepPlaying = autoplay;
    actualStart = 0;
    mediaOrigin = 0;
    status.textContent = t(hls ? "Preparing playback…" : "Loading…");
    clearSubtitleCues();
    redraw();
    try {
      await detach();
      if (request !== epoch) return;
      if (!hls) {
        attach(page.dataset.direct, request);
        return;
      }
      if (!usesHls && !nativeHls) {
        showError("This browser cannot play HLS. Open the original stream in an app.", request);
        return;
      }
      const response = await fetch(page.dataset.hlsStart, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          file: Number(page.dataset.file), start_ms: Math.round(desired * 1000),
          ...(selectedAudio && { audio: selectedAudio }),
        }),
      });
      if (response.status === 429) throw new Error("Too many active browser streams. Close one and retry.");
      if (response.status !== 202) throw new Error("Could not start browser playback.");
      const { url } = await response.json();
      if (request !== epoch) {
        void close(url);
        return;
      }
      session = url;
      if (media.defaultPlaybackRate !== 1) void setRate();
      for (;;) {
        const response = await fetch(url, { cache: "no-store" });
        if (request !== epoch) return;
        if (!response.ok || response.redirected) throw new Error("The browser playback session expired.");
        const info = await response.json();
        if (info.state === "failed") {
          const message = {
            unsupported: "This file requires H.264 or HEVC video and a supported audio track.",
            seek: "This file could not seek to the requested position.",
          }[info.error];
          throw new Error(message || "Conversion stopped. Try again or open the original stream.");
        }
        if (info.state === "ready") {
          actualStart = info.start_ms / 1000;
          setDuration(info.duration_ms / 1000);
          if (!selectedAudio && info.audio) {
            selectedAudio = info.audio;
            if ([...audio.options].some(option => option.value === selectedAudio)) audio.value = selectedAudio;
          }
          renderMediaInfo();
          attach(nativeHls ? `${info.stream}#t=0` : info.stream, request);
          void loadEmbeddedSubtitles();
          return;
        }
        await new Promise(resolve => setTimeout(resolve, 300));
        if (request !== epoch) return;
      }
    } catch (error) {
      showError(error.message, request);
    }
  }

  function seekTo(seconds) {
    cancelNext();
    const target = duration ? Math.max(0, Math.min(duration, seconds)) : Math.max(0, seconds);
    if (hls || !ready) void open(target, keepPlaying && !media.ended);
    else media.currentTime = target;
    return target;
  }

  function playNext() {
    if (next) location.assign(next);
  }

  function cancelNext() {
    if (!nextTimer) return;
    clearTimeout(nextTimer);
    nextTimer = undefined;
    // Only the countdown goes: not a status shown since.
    if (countdown?.isConnected) status.textContent = "";
    countdown = undefined;
  }

  function togglePlay() {
    cancelNext();
    if (!ready) {
      if (status.textContent === t("Preparing playback…") || status.textContent === t("Loading…")) {
        keepPlaying = true;
        return;
      }
      void open(desired, true);
    } else if (media.paused) {
      if (hls && media.ended) void open(0, true);
      else void media.play().catch(() => {});
    } else media.pause();
  }

  function trackLabel(track, count) {
    let language;
    try { language = languageNames?.of(track.language); } catch { /* malformed language tag */ }
    const base = language || (track.language === "und" ? "" : track.language);
    const name = [base, track.name].filter(Boolean).join(" · ") || `${t("Track")} ${count}`;
    return track.forced ? `${name} (${t("forced")})` : name;
  }

  async function listTracks() {
    if (trackListLoaded || (!hls && (infoPanel.hidden || page.dataset.container !== "WEBM"))) return;
    clearTimeout(statusPoll);
    trackStatus = "Reading media tracks…";
    renderMediaInfo();
    try {
      const response = await fetch(`${route}/tracks`, { cache: "no-store" });
      if (!response.ok || response.redirected) throw new Error();
      const data = await response.json();
      if (data.state === "pending") {
        statusPoll = setTimeout(listTracks, 1000);
        return;
      }
      trackListLoaded = true;
      mediaTracks = data.tracks ?? [];
      trackStatus = data.state === "ready" ? "" : "Track details unavailable.";
      renderMediaInfo();
      if (!hls || data.state !== "ready") return;
      const enabled = mediaTracks.filter(track => track.enabled);
      const tracks = enabled.filter(track => track.supported);
      const firstVideo = enabled.find(track => track.kind === "video");
      if ((firstVideo && !firstVideo.supported) ||
          (enabled.some(track => track.kind === "audio") && !tracks.some(track => track.kind === "audio"))) {
        showError("This file requires H.264 or HEVC video and a supported audio track.");
        return;
      }
      const audioTracks = tracks.filter(track => track.kind === "audio");
      if (audioTracks.length) {
        audio.replaceChildren(...audioTracks.map((track, i) => new Option(trackLabel(track, i + 1), track.id)));
        if (selectedAudio) audio.value = selectedAudio;
        else audio.selectedIndex = Math.max(0, audioTracks.findIndex(track => track.default));
        audioMenu.hidden = false;
      }
      tracks.filter(track => track.kind === "subtitle").forEach((track, i) => {
        subtitles.add(new Option(trackLabel(track, i + 1), `embedded:${track.id}`));
      });
      captionMenu.hidden = subtitles.options.length <= 1;
    } catch {
      trackStatus = "Track details unavailable.";
      renderMediaInfo();
    }
  }

  function clearSubtitleCues() {
    renderedCues = new Set();
    if (!embeddedTrack?.cues) return;
    for (const cue of [...embeddedTrack.cues]) embeddedTrack.removeCue(cue);
  }

  function renderEmbedded() {
    const items = embeddedCues.get(subtitles.value);
    if (!ready || !items || !embeddedTrack) return;
    for (const [key, cue] of items) {
      if (renderedCues.has(key)) continue;
      const end = toMedia(cue.end);
      if (end <= mediaOrigin) continue;
      embeddedTrack.addCue(new VTTCue(Math.max(mediaOrigin, toMedia(cue.start)), end, cue.text));
      renderedCues.add(key);
    }
  }

  function vttTime(time) {
    return time.split(":").reduce((seconds, field) => 60 * seconds + Number(field), 0);
  }

  async function loadEmbeddedSubtitles() {
    const key = subtitles.value;
    const url = session;
    if (!url || !key.startsWith("embedded:")) return;
    subtitleRequest?.abort();
    const request = new AbortController();
    subtitleRequest = request;
    try {
      const response = await fetch(`${url}/subs/${key.split(":")[1]}.vtt`, {
        cache: "no-store", signal: request.signal,
      });
      if (!response.ok || url !== session || key !== subtitles.value) return;
      const text = await response.text();
      if (url !== session || key !== subtitles.value) return;
      const items = embeddedCues.get(key) || new Map();
      for (const block of text.split(/\r?\n\r?\n/)) {
        const lines = block.split(/\r?\n/);
        const timing = lines.findIndex(line => line.includes(" --> "));
        if (timing < 0 || !lines[timing + 1]) continue;
        const [start, end] = lines[timing].split(" --> ").map(part => vttTime(part.trim().split(/\s/)[0]));
        if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) continue;
        const text = lines.slice(timing + 1).join("\n");
        items.set(`${start}:${end}:${text}`, { start, end, text });
      }
      while (items.size > 4000) items.delete(items.keys().next().value);
      embeddedCues.set(key, items);
      renderEmbedded();
    } catch { /* A seek may replace the subtitle session during this request. */ }
    finally { if (subtitleRequest === request) subtitleRequest = undefined; }
  }

  function retimeSidecar(track) {
    if (!track.cues) return;
    for (const cue of [...track.cues]) {
      if (!cueTimes.has(cue)) cueTimes.set(cue, [cue.startTime, cue.endTime]);
      const [start, end] = cueTimes.get(cue);
      const latest = Math.max(0, toMedia(end));
      cue.startTime = Math.min(latest, Math.max(0, toMedia(start)));
      cue.endTime = latest;
    }
  }

  function setSubtitle() {
    const selected = subtitles.value;
    captionMenu.classList.toggle("has-captions", Boolean(selected));
    clearSubtitleCues();
    if (embeddedTrack) embeddedTrack.mode = "disabled";
    for (let i = 0; i < sidecars.length; ++i) {
      const { track } = sidecars[i];
      if (selected === `sidecar:${i}`) {
        track.mode = "hidden";
        retimeSidecar(track);
        track.mode = "showing";
      } else track.mode = "disabled";
    }
    if (selected.startsWith("embedded:")) {
      embeddedTrack ||= media.addTextTrack("subtitles", t("Subtitles"));
      embeddedTrack.mode = "showing";
      renderEmbedded();
      void loadEmbeddedSubtitles();
    }
    if (selected) previousSubtitle = selected;
  }

  sidecars.forEach((element, index) => {
    element.addEventListener("load", () => retimeSidecar(element.track));
    subtitles.add(new Option(element.label, `sidecar:${index}`));
  });
  captionMenu.hidden = subtitles.options.length <= 1;
  function closeMenu(menu) {
    menu.open = false;
    menu.querySelector("summary").focus();
  }

  subtitles.addEventListener("change", () => {
    setSubtitle();
    closeMenu(captionMenu);
  });
  audio.addEventListener("change", () => {
    selectedAudio = audio.value;
    closeMenu(audioMenu);
    void open(position(), keepPlaying && !media.ended);
  });

  function showSkip(direction) {
    const before = position();
    const delta = Math.round(seekTo(before + direction * 10) - before);
    if (!delta) return;
    if (gesture.hidden || Math.sign(skipTotal) !== direction) skipTotal = 0;
    skipTotal += delta;
    gesture.dataset.direction = direction < 0 ? "back" : "forward";
    gesture.style.top = `${media.offsetTop + media.offsetHeight / 2}px`;
    gesture.querySelector("use").setAttribute("href", direction < 0 ? "#i-chevrons-left" : "#i-chevrons-right");
    select("gesture-time").textContent = skipText.format(skipTotal);
    gesture.hidden = false;
    clearTimeout(gestureTimer);
    gestureTimer = setTimeout(() => { gesture.hidden = true; }, 750);
  }

  // Moviestracker uses the outer video thirds for seeks and the centre for
  // playback. Seedpipe runs those seeks through its movie-time timeline.
  function videoClick(event) {
    const box = media.getBoundingClientRect();
    const fraction = (event.clientX - box.left) / box.width;
    const zone = fraction < 1 / 3 ? -1 : fraction > 2 / 3 ? 1 : 0;
    const now = performance.now();

    if (zone === 0) {
      const isDouble = lastTap?.zone === 0 && now - lastTap.at < 350;
      lastTap = { zone, at: now };
      // Preserve direct user activation for touch playback.
      if (event.pointerType === "touch" || event.sourceCapabilities?.firesTouchEvents) {
        togglePlay();
      } else {
        clearTimeout(centerClick);
        if (isDouble) {
          lastTap = undefined;
          fullscreen();
        } else centerClick = setTimeout(togglePlay, 350);
      }
    } else if (lastTap?.zone === zone && now - lastTap.at < 350) {
      lastTap = undefined;
      if (duration) showSkip(zone);
    } else {
      lastTap = { zone, at: now };
    }
    showControls();
  }

  function showControls() {
    clearTimeout(idleTimer);
    stage.classList.remove("is-idle");
    if (!media.paused && !media.ended && !menus.some(menu => menu.open)) {
      idleTimer = setTimeout(() => stage.classList.add("is-idle"), 2600);
    }
  }

  function fullscreen() {
    if (document.fullscreenElement) void document.exitFullscreen().catch(() => {});
    else if (stage.requestFullscreen) void stage.requestFullscreen().catch(() => {});
    else media.webkitEnterFullscreen?.();
  }

  function pip() {
    if (document.pictureInPictureElement) void document.exitPictureInPicture().catch(() => {});
    else if (media.requestPictureInPicture) void media.requestPictureInPicture().catch(() => {});
  }

  function preview(event) {
    if (!duration) return;
    const box = seek.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (event.clientX - box.left) / box.width));
    const tooltip = select("preview");
    tooltip.style.left = `${100 * ratio}%`;
    tooltip.textContent = timeText(ratio * duration);
    tooltip.hidden = false;
  }

  controls.hidden = false;
  media.controls = false;
  select("play").addEventListener("click", togglePlay);
  select("next-file").hidden = !next;
  select("next-file").addEventListener("click", playNext);
  select("mute").addEventListener("click", () => {
    if (media.volume === 0) {
      media.volume = lastAudibleVolume;
      media.muted = false;
    } else media.muted = !media.muted;
  });
  function placeVolume() {
    volumeOption.hidden = !narrow.matches;
    (narrow.matches ? volumeOption : select("sound")).append(volume);
  }

  placeVolume();
  narrow.addEventListener("change", placeVolume);
  volume.addEventListener("input", () => {
    media.volume = Number(volume.value);
    if (media.volume > 0) media.muted = false;
  });
  select("speed").addEventListener("change", (event) => {
    media.defaultPlaybackRate = Number(event.target.value);
    media.playbackRate = media.defaultPlaybackRate;
    closeMenu(settings);
    void setRate();
  });
  select("fullscreen").hidden = media.tagName !== "VIDEO" ||
    (!stage.requestFullscreen && !media.webkitEnterFullscreen);
  select("fullscreen").addEventListener("click", fullscreen);
  document.addEventListener("fullscreenchange", () => {
    const full = document.fullscreenElement === stage;
    iconButton("fullscreen", full ? "minimize" : "maximize", full ? "Exit fullscreen" : "Fullscreen");
    showControls();
  });
  select("pip").hidden = !document.pictureInPictureEnabled || !media.requestPictureInPicture;
  select("pip").addEventListener("click", pip);
  seek.addEventListener("input", () => {
    scrubbing = true;
    select("time").textContent = timeText(Number(seek.value));
    seek.setAttribute("aria-valuetext", select("time").textContent);
  });
  seek.addEventListener("change", () => {
    scrubbing = false;
    if (!touchSeek) seekTo(Number(seek.value));
  });
  seek.addEventListener("pointerdown", (event) => {
    if (event.pointerType === "touch") touchSeek = true;
  });
  seek.addEventListener("pointerup", (event) => {
    if (!touchSeek || event.pointerType !== "touch" || !duration) return;
    const rect = seek.getBoundingClientRect();
    seekTo(duration * Math.max(0, Math.min(1, (event.clientX - rect.left) / rect.width)));
    setTimeout(() => { touchSeek = false; }, 0);
  });
  seek.addEventListener("pointermove", preview);
  seek.addEventListener("pointerleave", () => { select("preview").hidden = true; });
  seek.addEventListener("pointercancel", () => { touchSeek = scrubbing = false; redraw(); });
  stage.addEventListener("pointermove", showControls);
  stage.addEventListener("pointerdown", showControls);
  if (media.tagName === "VIDEO") media.addEventListener("click", videoClick);
  for (const menu of menus) {
    menu.addEventListener("toggle", () => {
      if (menu.open) {
        for (const other of menus) {
          if (other !== menu) other.open = false;
        }
      }
      showControls();
    });
  }
  document.addEventListener("click", event => {
    for (const menu of menus) {
      if (!menu.contains(event.target)) menu.open = false;
    }
  });
  stage.addEventListener("keydown", event => {
    if (event.key === "Escape") {
      const current = menus.find(menu => menu.open);
      if (current) {
        closeMenu(current);
        event.preventDefault();
      }
      return;
    }
    if (event.altKey || event.ctrlKey || event.metaKey ||
        event.target.closest("button, summary, select, input, textarea")) return;
    switch (event.key.toLowerCase()) {
      case " ": case "k": togglePlay(); break;
      case "arrowleft": seekTo(position() - 5); break;
      case "arrowright": seekTo(position() + 5); break;
      case "j": seekTo(position() - 10); break;
      case "l": seekTo(position() + 10); break;
      case "f": fullscreen(); break;
      case "m": media.muted = !media.muted; break;
      case "n":
        if (!event.shiftKey || !next) return;
        playNext();
        break;
      case "c":
        subtitles.value = subtitles.value ? "" : previousSubtitle || subtitles.options[1]?.value || "";
        setSubtitle();
        break;
      default: return;
    }
    event.preventDefault();
    showControls();
  });

  media.addEventListener("error", () => {
    if (media.error && !usesHls) showError("Browser playback stopped. Try again or open the original stream.");
  });
  media.addEventListener("playing", () => {
    cancelNext();
    if (!ready) return;
    keepPlaying = true;
    played = true;
    clearTimeout(pauseTimer);
    iconButton("play", "pause", "Pause");
    showControls();
  });
  media.addEventListener("pause", () => {
    if (!ready || media.ended) return;
    keepPlaying = false;
    iconButton("play", "play", "Play");
    void report();
    showControls();
    if (hls) {
      clearTimeout(pauseTimer);
      pauseTimer = setTimeout(() => {
        desired = position();
        ++epoch;
        void detach();
      }, 10000);
    }
  });
  media.addEventListener("ended", () => {
    void report(true);
    iconButton("play", "again", "Replay");
    showControls();
    void close(session);
    session = undefined;
    // A page restored by Back must not resume at the end and hop on again.
    keepPlaying = false;
    if (!next) return;
    // Play all: on to the next file unless the viewer cancels.
    const cancel = document.createElement("button");
    cancel.type = "button";
    cancel.className = "underline";
    cancel.textContent = t("Cancel");
    cancel.addEventListener("click", cancelNext);
    countdown = cancel;
    status.replaceChildren(`${t("The next file starts in 5 seconds.")} `, cancel);
    nextTimer = setTimeout(playNext, 5000);
  });
  media.addEventListener("volumechange", () => {
    const silent = media.muted || media.volume === 0;
    if (media.volume > 0) lastAudibleVolume = media.volume;
    volume.value = silent ? 0 : media.volume;
    iconButton("mute", silent ? "volume-x" : "volume-2", silent ? "Unmute" : "Mute");
  });
  if (media.tagName === "VIDEO") {
    media.addEventListener("resize", () => {
      // Detaching HLS clears the intrinsic size until the next session loads.
      // Keep using the last known proportions while the media has no dimensions.
      if (media.videoWidth && media.videoHeight) {
        media.style.setProperty("--movie-aspect", `${media.videoWidth} / ${media.videoHeight}`);
        videoResolution = `${media.videoWidth} × ${media.videoHeight}`;
        renderMediaInfo();
      }
    });
  }
  media.addEventListener("durationchange", () => {
    if (!hls) setDuration(media.duration);
  });
  for (const event of ["timeupdate", "progress", "seeked"]) media.addEventListener(event, redraw);

  panelPreference(statsToggle, statsPanel, "stats", () => {
    if (statsPanel.hidden) statsRequest?.abort();
    else void refreshStats();
  });
  panelPreference(infoToggle, infoPanel, "info", () => {
    renderMediaInfo();
    if (!hls) void listTracks();
  });
  const statsHeartbeat = setInterval(refreshStats, 2000);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) statsRequest?.abort();
    else void refreshStats();
  });
  const heartbeat = setInterval(() => { if (!media.paused) void report(); }, 12000);
  const textHeartbeat = setInterval(loadEmbeddedSubtitles, 2500);
  window.addEventListener("pagehide", (event) => {
    desired = position();
    void report(false, true);
    ++epoch;
    clearTimeout(statusPoll);
    statsRequest?.abort();
    clearTimeout(centerClick);
    clearTimeout(gestureTimer);
    gesture.hidden = true;
    lastTap = undefined;
    cancelNext();
    if (!event.persisted) {
      clearInterval(statsHeartbeat);
      clearInterval(heartbeat);
      clearInterval(textHeartbeat);
    }
    void detach();
  });
  window.addEventListener("pageshow", event => {
    if (event.persisted) {
      void open(desired, keepPlaying);
      void listTracks();
    }
  });

  renderMediaInfo();
  void refreshStats();
  void open(desired);
  void listTracks();
})();
