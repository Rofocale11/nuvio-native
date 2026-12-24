//! English → Belarusian. Keys are the English as it reaches the viewer (HTML
//! entities kept, whitespace single); `{}` captures text, put back as `{0}`,
//! `{1}`, … or as a plural form, `{0:one|few|many}`. Patterns are tried in
//! order, so a narrower one comes before a wider one. Units (MiB, KiB/s) stay
//! as they are.

/// API problems: their HTTP status titles and details.
pub(super) const API: &[(&str, &str)] = &[
    ("Bad Request", "Няправільны запыт"),
    ("Unauthorized", "Патрабуецца аўтарызацыя"),
    ("Forbidden", "Доступ забаронены"),
    ("Not Found", "Не знойдзена"),
    ("Method Not Allowed", "Метад не дазволены"),
    ("Conflict", "Канфлікт"),
    ("Payload Too Large", "Занадта вялікі запыт"),
    ("Unsupported Media Type", "Тып даных не падтрымліваецца"),
    ("Range Not Satisfiable", "Запытаны дыяпазон недаступны"),
    ("Unprocessable Entity", "Немагчыма апрацаваць даныя"),
    ("Too Many Requests", "Зашмат запытаў"),
    ("Internal Server Error", "Унутраная памылка сервера"),
    ("Not Implemented", "Не рэалізавана"),
    ("Bad Gateway", "Памылка шлюза"),
    ("Service Unavailable", "Сэрвіс недаступны"),
    ("Gateway Timeout", "Шлюз не адказаў своечасова"),
    ("Request failed", "Не ўдалося выканаць запыт"),
    ("torrent not found", "торэнт не знойдзены"),
    ("file not found", "файл не знойдзены"),
    ("the torrent is not loaded", "торэнт не загружаны"),
    (
        "the torrent is asleep or closing",
        "торэнт спіць або закрываецца",
    ),
    (
        "the torrent is busy; retry shortly",
        "торэнт заняты. Паўтарыце спробу крыху пазней",
    ),
    (
        "the torrent is loading or busy; retry",
        "торэнт загружаецца або заняты. Паўтарыце спробу",
    ),
    (
        "torrent status temporarily unavailable",
        "стан торэнта часова недаступны",
    ),
    (
        "too many clients are reading events; retry later",
        "зашмат кліентаў чытаюць падзеі. Паўтарыце спробу пазней",
    ),
    (
        "expected a v1 magnet, info hash, http(s) link to a .torrent file, or torrent body",
        "чакаецца magnet-спасылка v1, інфа-хэш, http(s)-спасылка на файл .torrent або цела торэнта",
    ),
    (
        "category must be movie, series, music, other or none",
        "дапушчальныя значэнні category — movie, series, music, other або none",
    ),
    (
        "limit must be a whole number (at most 100 are returned)",
        "значэнне limit мусіць быць цэлым лікам (вяртаецца не больш за 100)",
    ),
    (
        "send a JSON object with valid category or artwork fields",
        "дашліце аб’ект JSON з карэктным полем category або палямі афармлення",
    ),
    (
        "Titles must be at most 512 bytes without control characters. URLs must be absolute HTTP(S) URLs without credentials and at most 2048 bytes.",
        "Назвы — да 512 байтаў без кіравальных сімвалаў. URL — абсалютныя адрасы HTTP(S) без уліковых даных, да 2048 байтаў.",
    ),
    (
        "torrent details could not be saved; retry",
        "не ўдалося захаваць звесткі пра торэнт. Паўтарыце спробу",
    ),
    (
        "no magnet add is running or recently failed for this info hash",
        "для гэтага інфа-хэша няма ні актыўных, ні нядаўніх няўдалых спроб дадаць magnet-спасылку",
    ),
    (
        "torrent removal could not be committed; retry",
        "не ўдалося завяршыць выдаленне торэнта. Паўтарыце спробу",
    ),
    (
        "four pieces of this torrent exceed the server's payload memory limit (the cache size, or 256 MiB if larger)",
        "чатыры часткі гэтага торэнта перавышаюць ліміт памяці сервера для даных (памер кэша або 256 MiB, калі гэта больш)",
    ),
    (
        "torrent metadata is still resolving or registration is temporarily unavailable; retry",
        "метаданыя торэнта яшчэ загружаюцца або рэгістрацыя часова недаступная. Паўтарыце спробу",
    ),
    (
        "no peer sent the torrent's metadata within the metadata timeout; try again later or upload the .torrent file",
        "ніводзін пір не даслаў метаданыя торэнта своечасова. Паўтарыце спробу пазней або загрузіце файл .torrent",
    ),
    (
        "the torrent's metadata could not be fetched from peers; try again later or upload the .torrent file",
        "не ўдалося атрымаць метаданыя торэнта ад піраў. Паўтарыце спробу пазней або загрузіце файл .torrent",
    ),
    (
        "the torrent file is not valid BitTorrent v1 metainfo",
        "файл торэнта не змяшчае карэктных метаданых BitTorrent v1",
    ),
    (
        "the add was cancelled before the torrent's metadata arrived",
        "дадаванне скасавана да атрымання метаданых торэнта",
    ),
    (
        "adding the torrent failed unexpectedly; see the server log",
        "падчас дадавання торэнта адбылася нечаканая памылка. Глядзіце журнал сервера",
    ),
    (
        "could not read the torrent request body or it exceeds the request limit",
        "не ўдалося прачытаць цела запыту на торэнт або яго памер перавышае ліміт",
    ),
    (
        "use application/json, application/x-bittorrent or multipart/form-data",
        "выкарыстоўвайце application/json, application/x-bittorrent або multipart/form-data",
    ),
    (
        "send Content-Type: application/json",
        "дашліце Content-Type: application/json",
    ),
    (
        "send Content-Type: application/json (the body may be empty)",
        "дашліце Content-Type: application/json (цела можа быць пустым)",
    ),
    (
        "send a JSON object with link and optional file, start_bytes, prebuffer_seconds (0 or more, or \"auto\"), ttl_seconds and wait_seconds (0 to 120)",
        "дашліце аб’ект JSON з полем link і неабавязковымі палямі file, start_bytes, prebuffer_seconds (0 і больш або «auto»), ttl_seconds і wait_seconds (ад 0 да 120)",
    ),
    (
        "send a JSON object with optional file and ttl_seconds",
        "дашліце аб’ект JSON з неабавязковымі палямі file і ttl_seconds",
    ),
    (
        "send a JSON object with position_ms and an optional duration_ms, in milliseconds",
        "дашліце аб’ект JSON з полем position_ms і неабавязковым полем duration_ms у мілісекундах",
    ),
    (
        "send no body or a JSON object with optional start_bytes (below the file size) and seconds (non-negative, or \"auto\")",
        "дашліце запыт без цела або аб’ект JSON з неабавязковымі палямі start_bytes (менш за памер файла) і seconds (0 і больш або «auto»)",
    ),
    (
        "send no body or a JSON object",
        "дашліце запыт без цела або аб’ект JSON",
    ),
    (
        "ttl_seconds must be between 1 and 43200",
        "значэнне ttl_seconds мусіць быць ад 1 да 43200",
    ),
    (
        "no prebuffer session for this file",
        "для гэтага файла няма сеанса папярэдняй буферызацыі",
    ),
    (
        "the torrent already has four prebuffer sessions of callers' own; cancel one or wait for one to end",
        "кліенты ўжо запусцілі чатыры сеансы папярэдняй буферызацыі гэтага торэнта. Скасуйце адзін або дачакайцеся яго завяршэння",
    ),
    (
        "resume positions are kept only with persistence on",
        "пазіцыі прагляду захоўваюцца, толькі калі ўключана захаванне",
    ),
    (
        "the store could not save the resume position; retry",
        "не ўдалося запісаць пазіцыю прагляду ў сховішча. Паўтарыце спробу",
    ),
    (
        "sort is hash, name, added or size; order is asc or desc; limit is 1 to 500; cursor must come from X-Next-Cursor of the same sort and order",
        "sort — hash, name, added або size, order — asc або desc, limit — ад 1 да 500. Вазьміце cursor з X-Next-Cursor з такімі ж значэннямі sort і order",
    ),
    (
        "send a JSON object with only cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib and update_check",
        "дашліце аб’ект JSON толькі з палямі cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib і update_check",
    ),
    (
        "Persistence is off, so engine settings cannot be saved.",
        "Захаванне выключана, таму захаваць налады рухавіка немагчыма.",
    ),
    (
        "Could not save the settings. Try again.",
        "Не ўдалося захаваць налады. Паўтарыце спробу.",
    ),
    (
        "this host cannot restart the engine; restart seedpipe instead",
        "гэты хост не можа перазапусціць рухавік. Перазапусціце seedpipe",
    ),
    (
        "this host manages the server's lifecycle; stop it there",
        "жыццёвым цыклам сервера кіруе гэты хост. Спыніце сервер на ім",
    ),
    (
        "the server could not generate a pairing code",
        "сервер не змог стварыць код спалучэння",
    ),
    (
        "use a loopback connection or authenticated HTTPS for management",
        "для кіравання выкарыстоўвайце лакальнае злучэнне або HTTPS з аўтэнтыфікацыяй",
    ),
    (
        "access was denied; wait before asking again",
        "у доступе адмоўлена. Пачакайце, перш чым запытваць доступ зноў",
    ),
    (
        "the last access request from this device still waits for an answer; wait a few seconds before asking again",
        "апошні запыт доступу з гэтай прылады яшчэ чакае адказу. Пачакайце некалькі секунд, перш чым запытваць доступ зноў",
    ),
    (
        "too many apps are asking for access; answer them or wait a few minutes",
        "зашмат праграм запытваюць доступ. Адкажыце ім або пачакайце некалькі хвілін",
    ),
    (
        "the server could not make an access request",
        "сервер не змог стварыць запыт на доступ",
    ),
    (
        "this access request has expired or was already answered; ask again",
        "тэрмін дзеяння запыту на доступ скончыўся або на яго ўжо адказалі. Запытайце доступ зноў",
    ),
    (
        "this request has expired or was already answered",
        "тэрмін дзеяння запыту скончыўся або на яго ўжо адказалі",
    ),
    (
        "send a small JSON object as the API reference describes",
        "дашліце невялікі аб’ект JSON, як апісана ў даведніку API",
    ),
    (
        "the pairing code is wrong, used or expired; issue a new one",
        "код спалучэння няправільны, ужо выкарыстаны або страціў сілу. Стварыце новы",
    ),
    (
        "wait a second before trying another code",
        "пачакайце секунду, перш чым спрабаваць іншы код",
    ),
    (
        "wait a second before trying another token",
        "пачакайце секунду, перш чым спрабаваць іншы токен",
    ),
    (
        "a valid Seedpipe credential is required",
        "патрэбны сапраўдныя ўліковыя даныя Seedpipe",
    ),
    (
        "without a token, torrents are added only through localhost or a loopback address; set a token to use another",
        "без токена торэнты можна дадаваць толькі праз localhost або адрас зваротнай пятлі. Каб выкарыстоўваць іншы адрас, задайце токен",
    ),
    (
        "cross-site requests cannot change this server without a token",
        "запыты з іншых сайтаў не могуць уносіць змены на гэтым серверы без токена",
    ),
    (
        "without a token, the API answers only to localhost or an IP address; set a token to use a host name",
        "без токена API адказвае толькі на запыты да localhost або IP-адраса. Каб выкарыстоўваць імя хоста, задайце токен",
    ),
    (
        "without a token, playback answers only to IP addresses, localhost, local names and names allowed with --allow-host",
        "без токена прайграванне даступнае толькі праз IP-адрасы, localhost, лакальныя імёны і імёны, дазволеныя праз --allow-host",
    ),
    (
        "too many .torrent fetches at once; try again",
        "зашмат адначасовых загрузак .torrent. Паўтарыце спробу",
    ),
    (
        "fetching .torrent files is shut down",
        "загрузка файлаў .torrent спынена",
    ),
    (
        "no HTTP client for .torrent links",
        "няма HTTP-кліента для спасылак на .torrent",
    ),
    (
        "this server cannot fetch .torrent links over its configured network path",
        "гэты сервер не можа загружаць файлы .torrent па спасылках праз наладжаны сеткавы маршрут",
    ),
    (
        "the .torrent link did not answer in time",
        "адказ на запыт па спасылцы на .torrent не прыйшоў своечасова",
    ),
    (
        "the .torrent link could not be reached",
        "спасылка на .torrent недаступная",
    ),
    (
        "the .torrent link redirected nowhere",
        "у перанакіраванні са спасылкі на .torrent няма адраса",
    ),
    (
        "the .torrent link made too many redirects, or one off HTTP",
        "спасылка на .torrent выклікала зашмат перанакіраванняў або пераход за межы HTTP",
    ),
    (
        "the .torrent link answered with an error status",
        "запыт па спасылцы на .torrent вярнуў памылку",
    ),
    (
        "the .torrent link is larger than a .torrent file can be (16 MiB)",
        "памер даных па спасылцы перавышае ліміт для файла .torrent (16 MiB)",
    ),
    (
        "the .torrent download was cut short",
        "загрузка .torrent перарвалася",
    ),
    (
        "the .torrent link did not answer with a .torrent file",
        "па спасылцы на .torrent атрыманы даныя іншага фармату",
    ),
    (
        "the torrent failed; remove it and add it again",
        "памылка торэнта. Выдаліце яго і дадайце зноў",
    ),
    // Engine settings that fail validation (EngineSettings::validate).
    (
        "{} must be between {} and {}.",
        "{0t}: значэнне мусіць быць ад {1} да {2t}.",
    ),
    ("Memory cache", "Кэш у памяці"),
    ("Cache burst", "Пашырэнне кэша"),
    ("Cache burst (0 for off)", "Пашырэнне кэша (0 — выключана)"),
    ("Peers per torrent", "Піраў на торэнт"),
    ("Stall timeout", "Час чакання даных"),
    (
        "Download limit (0 for none)",
        "Ліміт загрузкі (0 — без абмежавання)",
    ),
    (
        "Upload limit (0 for none)",
        "Ліміт раздачы (0 — без абмежавання)",
    ),
    ("{n} seconds", "{0} {0:секунда|секунды|секунд}"),
    // Network access (network_access.rs), which the console shows too.
    (
        "Network access settings are open only to apps on this device.",
        "Налады сеткавага доступу даступныя толькі праграмам на гэтай прыладзе.",
    ),
    (
        "Network access settings are unavailable.",
        "Налады сеткавага доступу недаступныя.",
    ),
    (
        "The certificate has expired. Import a new one.",
        "Тэрмін дзеяння сертыфіката скончыўся. Імпартуйце новы.",
    ),
    (
        "The certificate is not valid yet. Check the date on this device.",
        "Сертыфікат яшчэ не дзейнічае. Праверце дату на гэтай прыладзе.",
    ),
    (
        "Could not read the saved network settings.",
        "Не ўдалося прачытаць захаваныя налады сеткі.",
    ),
    (
        "Could not apply the network settings.",
        "Не ўдалося ўжыць налады сеткі.",
    ),
    (
        "Could not save the network settings.",
        "Не ўдалося захаваць налады сеткі.",
    ),
    (
        "Could not listen on HTTPS port {n} ({}).",
        "Не ўдалося адкрыць порт HTTPS {0} ({1}).",
    ),
    (
        "Enter an HTTPS port from 1 to 65535.",
        "Увядзіце порт HTTPS ад 1 да 65535.",
    ),
    (
        "Enter a hostname or IP address without a port.",
        "Увядзіце імя хоста або IP-адрас без порта.",
    ),
    (
        "Enter at most {n} web origins.",
        "Увядзіце не больш за {0} вэб-адрасоў.",
    ),
    (
        "Enter exact web origins for HTTPS. Wildcards are unavailable.",
        "Увядзіце дакладныя вэб-адрасы для HTTPS. Падстаноўныя знакі не падтрымліваюцца.",
    ),
    (
        "Import both the certificate chain and its private key.",
        "Імпартуйце ланцужок сертыфікатаў і адпаведны закрыты ключ.",
    ),
    (
        "Each PEM file must be at most 64 KiB.",
        "Памер кожнага файла PEM не павінен перавышаць 64 KiB.",
    ),
    (
        "Could not read the PEM certificate chain.",
        "Не ўдалося прачытаць ланцужок сертыфікатаў PEM.",
    ),
    (
        "Import a PEM certificate chain to enable HTTPS.",
        "Каб уключыць HTTPS, імпартуйце ланцужок сертыфікатаў PEM.",
    ),
    (
        "Enter a valid HTTPS hostname.",
        "Увядзіце карэктнае імя хоста для HTTPS.",
    ),
    (
        "Could not read the leaf certificate.",
        "Не ўдалося прачытаць канцавы сертыфікат.",
    ),
    (
        "The certificate does not cover this hostname.",
        "Сертыфікат не ахоплівае гэтае імя хоста.",
    ),
    (
        "Enter the hostname if the certificate does not have a single non-wildcard DNS name.",
        "Увядзіце імя хоста, калі ў сертыфікаце няма роўна аднаго DNS-імя без падстаноўных знакаў.",
    ),
    (
        "Import an unencrypted PEM private key.",
        "Імпартуйце незашыфраваны закрыты ключ PEM.",
    ),
    (
        "The private key does not match the certificate or uses an unsupported algorithm.",
        "Закрыты ключ не адпавядае сертыфікату або выкарыстоўвае алгарытм, які не падтрымліваецца.",
    ),
];

/// The web console.
#[cfg(feature = "web-ui")]
pub(super) const UI: &[(&str, &str)] = &[
    // Page titles (translated only whole) and the frame.
    ("Library · seedpipe", "Бібліятэка · seedpipe"),
    ("Settings · seedpipe", "Налады · seedpipe"),
    ("Sign in · seedpipe", "Уваход · seedpipe"),
    ("Skip to content", "Перайсці да змесціва"),
    ("Main navigation", "Асноўная навігацыя"),
    ("Library", "Бібліятэка"),
    ("Settings", "Налады"),
    ("API reference", "Даведнік API"),
    ("Sign out", "Выйсці"),
    ("Language", "Мова"),
    // Access requests.
    ("asks for access.", "запытвае доступ."),
    (
        "Allow it only if you asked for it and it shows the number",
        "Дазваляйце доступ, толькі калі вы самі яго запыталі і праграма паказвае лік",
    ),
    (
        "It can then manage torrents and settings.",
        "Праграма зможа кіраваць торэнтамі і наладамі.",
    ),
    (
        "This also turns on Control from network: any device on this network that has the token can then manage seedpipe. The token travels unencrypted, so allow it only on a network you trust.",
        "Таксама ўключыцца «Кіраванне з сеткі». Любая прылада ў гэтай сетцы з токенам зможа кіраваць seedpipe. Токен перадаецца без шыфравання, таму дазваляйце доступ толькі ў сетцы, якой давяраеце.",
    ),
    ("Don't allow", "Не дазваляць"),
    ("Allow", "Дазволіць"),
    ("Access allowed.", "Доступ дазволены."),
    (
        "Access allowed. Control from network is on now.",
        "Доступ дазволены. Кіраванне з сеткі цяпер уключана.",
    ),
    ("Access denied.", "У доступе адмоўлена."),
    (
        "This request has expired or was already answered.",
        "Тэрмін дзеяння запыту скончыўся або на яго ўжо адказалі.",
    ),
    // Sign-in.
    ("Sign in to seedpipe", "Уваход у seedpipe"),
    ("Management token", "Токен кіравання"),
    (
        "Shown on your TV under Phone, or set with",
        "Паказаны на тэлевізары ў раздзеле «Тэлефон» або задаецца параметрам",
    ),
    ("on the daemon.", "пры запуску дэмана."),
    ("Sign in", "Увайсці"),
    ("Or a pairing code", "Або код спалучэння"),
    (
        "Scan the QR code that",
        "Адсканіруйце QR-код, які паказвае каманда",
    ),
    (
        "prints, or type its code. A code works once, for five minutes.",
        "або ўвядзіце яе код. Код аднаразовы і дзейнічае пяць хвілін.",
    ),
    ("Pair this device", "Падключыць гэту прыладу"),
    (
        "The management token was rejected.",
        "Токен кіравання адхілены.",
    ),
    (
        "The pairing code was rejected: it is wrong, used or expired. Run seedpipe pair for a new one.",
        "Код спалучэння адхілены. Ён няправільны, ужо выкарыстаны або страціў сілу. Выканайце seedpipe pair, каб атрымаць новы.",
    ),
    (
        "Too many sign-in attempts from this device. Wait a moment and try again.",
        "Зашмат спроб уваходу з гэтай прылады. Крыху пачакайце і паўтарыце спробу.",
    ),
    // The library page.
    ("Now streaming", "Зараз прайграецца"),
    ("Paste link", "Уставіць спасылку"),
    ("Add torrent", "Дадаць торэнт"),
    ("Adding torrent…", "Дадаванне торэнта…"),
    (
        "Live updates stopped, so this page may be out of date.",
        "Абнаўленне ў рэальным часе спынілася. Звесткі на старонцы маглі састарэць.",
    ),
    ("Reload", "Абнавіць"),
    ("is out.", "ужо даступны."),
    ("What's new", "Што новага"),
    (
        "Update it the way you installed it; on the TV, Settings &gt; About &gt; Check for updates installs it or names the file to install.",
        "Абнавіце праграму тым жа спосабам, якім усталёўвалі. На тэлевізары выберыце «Налады &gt; Пра праграму &gt; Праверыць абнаўленні». Праграма ўсталюе абнаўленне або пакажа, які файл трэба ўсталяваць.",
    ),
    ("Dismiss", "Схаваць"),
    ("Drop a", "Перацягніце файл"),
    ("file anywhere or", "у любое месца або"),
    ("choose one", "выберыце яго"),
    (
        ", or paste a magnet link with",
        ", ці ўстаўце magnet-спасылку клавішамі",
    ),
    ("Search torrents", "Пошук торэнтаў"),
    (
        "Title, torrent name or info hash",
        "Назва, імя торэнта або інфа-хэш",
    ),
    ("Sort", "Сартаванне"),
    ("Apply", "Ужыць"),
    ("Filter by category", "Фільтр паводле катэгорыі"),
    ("All", "Усе"),
    ("No category", "Без катэгорыі"),
    ("Movie", "Фільм"),
    ("Series", "Серыял"),
    ("Music", "Музыка"),
    ("Other", "Іншае"),
    ("Newest first", "Спачатку новыя"),
    ("Name", "Паводле назвы"),
    ("Largest first", "Спачатку вялікія"),
    ("Files", "Файлы"),
    (
        "Playlist link (.m3u)",
        "Спасылка на спіс прайгравання (.m3u)",
    ),
    ("Copy magnet link", "Скапіяваць magnet-спасылку"),
    ("Description page", "Старонка апісання"),
    ("Edit details", "Змяніць звесткі"),
    ("Debug report", "Справаздача для адладкі"),
    ("Remove…", "Выдаліць…"),
    ("Close add torrent", "Закрыць акно дадавання торэнта"),
    ("Close", "Закрыць"),
    ("Close dialog", "Закрыць акно"),
    ("Loading…", "Загрузка…"),
    (
        "Could not load this. Check the connection, then close this and try again.",
        "Не ўдалося загрузіць. Праверце злучэнне, закрыйце акно і паўтарыце спробу.",
    ),
    (
        "The server refused that request (",
        "Сервер адхіліў запыт (",
    ),
    (
        "). Reload the page and try again.",
        "). Абнавіце старонку і паўтарыце спробу.",
    ),
    (
        "Could not reach Seedpipe. Check the connection and try again.",
        "Не ўдалося звязацца з Seedpipe. Праверце злучэнне і паўтарыце спробу.",
    ),
    ("No torrents yet", "Торэнтаў пакуль няма"),
    (
        "Add a magnet link, info hash or .torrent file to get started.",
        "Каб пачаць, дадайце magnet-спасылку, інфа-хэш або файл .torrent.",
    ),
    (
        "No torrents match your filters.",
        "Ніводзін торэнт не адпавядае фільтрам.",
    ),
    ("Clear filters", "Скінуць фільтры"),
    ("{n} torrents", "{0} {0:торэнт|торэнты|торэнтаў}"),
    ("{n} torrent", "{0} {0:торэнт|торэнты|торэнтаў}"),
    ("{n} seeders", "{0} {0:сід|сіды|сідаў}"),
    ("{n} seeder", "{0} {0:сід|сіды|сідаў}"),
    ("{n} peers", "{0} {0:пір|піры|піраў}"),
    ("New", "Новае"),
    ("Continue watching", "Працягнуць прагляд"),
    (", play from the start", ", прайграць з пачатку"),
    (
        "Removed from Continue watching.",
        "Прыбрана з раздзела «Працягнуць прагляд».",
    ),
    // Card states.
    ("Playing", "Прайграецца"),
    (
        "A player is streaming from this torrent.",
        "Плэер атрымлівае паток з гэтага торэнта.",
    ),
    ("Buffering", "Буферызацыя"),
    (
        "Getting the start of a file ready to play.",
        "Пачатак файла рыхтуецца да прайгравання.",
    ),
    ("Slow", "Павольна"),
    (
        "The download is slower than the video needs.",
        "Хуткасці загрузкі не хапае для прайгравання відэа.",
    ),
    ("Idle", "Прастой"),
    (
        "Resting to save resources. It wakes when you press play.",
        "Адпачывае, каб зберагчы рэсурсы. Прачнецца, калі вы пачняце прагляд.",
    ),
    ("Looking for peers", "Пошук піраў"),
    (
        "Loaded, but no peers are connected yet, so nothing can download.",
        "Торэнт загружаны, але піры яшчэ не падключыліся, таму загрузка даных пакуль немагчымая.",
    ),
    ("Ready to play", "Гатовы да прагляду"),
    (
        "Loaded and connected to the swarm.",
        "Торэнт загружаны і падключаны да рою.",
    ),
    ("Not started", "Не запушчаны"),
    (
        "Temporary · removed when idle",
        "Часовы · выдаліцца пры прастоі",
    ),
    (
        "Not saved in the library and saves no positions: removed 5 minutes after nothing plays from it. Keep saves it.",
        "Не захоўваецца ў бібліятэцы і не запамінае пазіцый прагляду. Выдаліцца праз 5 хвілін пасля спынення прайгравання. Націсніце «Пакінуць», каб захаваць торэнт.",
    ),
    ("Keep", "Пакінуць"),
    ("Kept in the library.", "Торэнт пакінуты ў бібліятэцы."),
    ("Could not keep the torrent", "Не ўдалося пакінуць торэнт"),
    (
        "Saved in the library. It starts when you press play.",
        "Торэнт захаваны ў бібліятэцы. Запусціцца, калі вы пачняце прагляд.",
    ),
    // Card and file controls.
    (
        "Resume or start over {}",
        "Працягнуць або пачаць спачатку: {0}",
    ),
    (
        "Choose a file to play from {}",
        "Выбраць файл для прагляду: {0}",
    ),
    (
        "Copy stream link for {}",
        "Скапіяваць спасылку на паток: {0}",
    ),
    (
        "Copy playlist link for {}",
        "Скапіяваць спасылку на спіс прайгравання: {0}",
    ),
    ("Copy stream link", "Скапіяваць спасылку на паток"),
    (
        "Copy playlist link",
        "Скапіяваць спасылку на спіс прайгравання",
    ),
    ("More actions for {}", "Іншыя дзеянні: {0}"),
    ("Watch in browser: {}", "Глядзець у браўзеры: {0}"),
    ("Watch in browser", "Глядзець у браўзеры"),
    ("Start over {}", "З пачатку: {0}"),
    ("Start over", "З пачатку"),
    ("Resume {n}, {}", "Працягнуць з {0}: {1}"),
    ("Resume {n}", "Працягнуць з {0}"),
    ("Play all", "Прайграць усе"),
    ("Play {}", "Прайграць {0}"),
    ("Play", "Прайграць"),
    ("Forget where it stopped", "Забыць пазіцыю прагляду"),
    ("Forget where {} stopped", "Забыць пазіцыю прагляду: {0}"),
    ("Watched", "Прагледжана"),
    ("Stopped at {n} of {n}", "Спынена на {0} з {1}"),
    ("Stopped at {n}", "Спынена на {0}"),
    ("Watched to about {n}%", "Прагледжана каля {0}%"),
    ("Other files", "Іншыя файлы"),
    ("Subtitles:", "Субцітры:"),
    ("Stream link: {}", "Спасылка на паток: {0}"),
    ("Stream link", "Спасылка на паток"),
    // The torrent's page and the player.
    ("Peers", "Піры"),
    (
        "{n} connected, {n} seeding, {n} known",
        "падключана: {0}, раздаюць: {1}, вядома: {2}",
    ),
    ("Playlist (.m3u)", "Спіс прайгравання (.m3u)"),
    ("Size", "Памер"),
    ("{b} in {n} files", "{0}, {1} {1:файл|файлы|файлаў}"),
    ("{b} in {n} file", "{0}, {1} {1:файл|файлы|файлаў}"),
    ("Added", "Дададзены"),
    ("Info hash", "Інфа-хэш"),
    ("Magnet link", "Magnet-спасылка"),
    ("Back to the library", "Назад у бібліятэку"),
    ("No debug report", "Няма справаздачы для адладкі"),
    ("Not in the library", "Няма ў бібліятэцы"),
    (
        "This torrent is not in the library. It may have been removed.",
        "Гэтага торэнта няма ў бібліятэцы. Магчыма, яго выдалілі.",
    ),
    (
        "This torrent is not in the library.",
        "Гэтага торэнта няма ў бібліятэцы.",
    ),
    ("Cannot play this here", "Тут немагчыма прайграць гэты файл"),
    (
        "Browsers play MP4, WebM and Ogg video and common audio files. Open the torrent's page for a stream link to use in an app.",
        "Браўзеры прайграюць відэа ў фарматах MP4, WebM і Ogg, а таксама распаўсюджаныя аўдыяфайлы. Адкрыйце старонку торэнта, каб атрымаць спасылку на паток для праграмы.",
    ),
    (
        "This torrent is not loaded right now, so there is no report. Play something from it, then try again.",
        "Гэты торэнт зараз не загружаны, таму справаздачы няма. Запусціце любы файл з торэнта і паўтарыце спробу.",
    ),
    (
        "The torrent is busy. Go back and try again in a moment.",
        "Торэнт заняты. Вярніцеся і паўтарыце спробу крыху пазней.",
    ),
    ("Resumes at", "Прагляд працягнецца з"),
    (
        ". If your player starts at the beginning, jump to {}.",
        ". Калі плэер пачне прайграванне з пачатку, пераматайце на {0}.",
    ),
    (
        "This browser cannot play it here.",
        "Гэты браўзер не можа прайграць файл тут.",
    ),
    ("Open the stream", "Адкрыць паток"),
    (
        "Not playing, or no sound? Some codecs play only in an app such as VLC: give it the",
        "Не прайграецца або няма гуку? Некаторыя кодэкі працуюць толькі ў праграмах накшталт VLC. Адкрыйце ў такой праграме",
    ),
    ("stream link", "спасылку на паток"),
    // Dialogs.
    ("Edit torrent details", "Змяніць звесткі пра торэнт"),
    ("Category", "Катэгорыя"),
    ("Title", "Назва"),
    ("Original title", "Арыгінальная назва"),
    ("Optional", "Неабавязкова"),
    ("Poster URL", "URL постара"),
    ("Poster preview", "Папярэдні прагляд постара"),
    ("Description URL", "URL апісання"),
    ("Save details", "Захаваць звесткі"),
    ("Saving…", "Захаванне…"),
    ("Cancel", "Скасаваць"),
    ("Remove", "Выдаліць"),
    (
        "? Any open streams for this torrent will stop.",
        "? Усе адкрытыя патокі гэтага торэнта спыняцца.",
    ),
    ("Remove torrent", "Выдаліць торэнт"),
    ("Remove all", "Выдаліць усе"),
    (
        "Remove {n} torrents?",
        "Выдаліць {0} {0:торэнт|торэнты|торэнтаў}?",
    ),
    (
        "Remove {n} torrent?",
        "Выдаліць {0} {0:торэнт|торэнты|торэнтаў}?",
    ),
    (
        "Any open streams for these torrents will stop.",
        "Усе адкрытыя патокі гэтых торэнтаў спыняцца.",
    ),
    ("no trackers", "няма трэкераў"),
    ("{n} trackers", "{0} {0:трэкер|трэкеры|трэкераў}"),
    ("1 tracker", "1 трэкер"),
    (
        "This browser could not copy automatically. The link is selected: press",
        "Браўзер не змог аўтаматычна скапіяваць спасылку. Яна вылучана. Націсніце",
    ),
    (
        ", or long-press it on a phone.",
        "або націсніце і ўтрымлівайце спасылку на тэлефоне.",
    ),
    ("Copy again", "Скапіяваць зноў"),
    ("Magnet link copied.", "Magnet-спасылка скапіявана."),
    (
        "Selected. Copy it with your keyboard.",
        "Вылучана. Скапіюйце з дапамогай клавіятуры.",
    ),
    ("Stream URL for your player", "Адрас патоку для плэера"),
    (
        "Playlist URL for your player",
        "Адрас спіса прайгравання для плэера",
    ),
    ("M3U playlist", "Спіс прайгравання M3U"),
    (
        "This link works on this device. For another device, set a reachable playback address in",
        "Спасылка працуе на гэтай прыладзе. Для іншай прылады пазначце даступны адрас прайгравання ў раздзеле",
    ),
    (
        "Expires in {n} hours.",
        "Тэрмін дзеяння скончыцца праз {0} {0:гадзіну|гадзіны|гадзін}.",
    ),
    (
        "Expires in {n} hour.",
        "Тэрмін дзеяння скончыцца праз {0} {0:гадзіну|гадзіны|гадзін}.",
    ),
    (
        "Expires in {n} minutes.",
        "Тэрмін дзеяння скончыцца праз {0} {0:хвіліну|хвіліны|хвілін}.",
    ),
    (
        "Expires in {n} minute.",
        "Тэрмін дзеяння скончыцца праз {0} {0:хвіліну|хвіліны|хвілін}.",
    ),
    (
        "Expires in {n} seconds.",
        "Тэрмін дзеяння скончыцца праз {0} {0:секунду|секунды|секунд}.",
    ),
    (
        "Expires in {n} second.",
        "Тэрмін дзеяння скончыцца праз {0} {0:секунду|секунды|секунд}.",
    ),
    ("Back to files", "Назад да файлаў"),
    ("Share…", "Падзяліцца…"),
    ("Audio track", "Гукавая дарожка"),
    ("Fullscreen", "На ўвесь экран"),
    ("Next file", "Наступны файл"),
    ("Next:", "Далей:"),
    ("Media player", "Медыяплэер"),
    ("Movie position", "Пазіцыя ў фільме"),
    ("Mute", "Выключыць гук"),
    (
        "Open the original stream in an app",
        "Адкрыць зыходны паток у праграме",
    ),
    ("PiP", "Відарыс у відарысе"),
    ("Picture-in-picture", "Відарыс у відарысе"),
    ("Playback speed", "Хуткасць прайгравання"),
    ("Torrent statistics", "Статыстыка торэнта"),
    ("Media info", "Звесткі пра файл"),
    ("Download speed", "Хуткасць загрузкі"),
    ("Upload speed", "Хуткасць раздачы"),
    ("Connected seeders", "Падключаныя сіды"),
    ("Connected peers", "Падключаныя піры"),
    ("File size", "Памер файла"),
    ("Torrent size", "Памер торэнта"),
    ("Downloaded this session", "Загружана за сеанс"),
    ("Pieces in memory", "Часткі ў памяці"),
    ("File format", "Фармат файла"),
    ("Duration", "Працягласць"),
    ("Resolution", "Раздзяляльнасць"),
    ("Subtitles off", "Без субцітраў"),
    ("Subtitles", "Субцітры"),
    ("Volume", "Гучнасць"),
    ("Open in VLC", "Адкрыць у VLC"),
    ("Copy link", "Скапіяваць спасылку"),
    ("Link copied.", "Спасылка скапіявана."),
    ("Copied ✓", "Скапіявана ✓"),
    (
        "Paste it into your media player’s network stream field.",
        "Устаўце яе ў поле сеткавага патоку ў сваім медыяплэеры.",
    ),
    // Buffering and stream statistics.
    ("Starting to buffer…", "Пачынаецца буферызацыя…"),
    ("Buffering ended.", "Буферызацыя завершана."),
    (
        "Buffered {b} · ready to play.",
        "У буферы {0} · можна глядзець.",
    ),
    (
        "Buffering {n}% · {b} of {b}",
        "Буферызацыя {0}% · {1} з {2}",
    ),
    ("Buffering {n}%", "Буферызацыя {0}%"),
    ("{b} of {b}", "{0} з {1}"),
    ("about {n} s left", "засталося каля {0} с"),
    ("Auto: {n} s", "Аўта: {0} с"),
    ("Auto: measuring", "Аўта: вымярэнне"),
    (
        "Memory holds {n} s of the {n} s asked. A larger Memory cache in Settings holds more.",
        "У памяці змяшчаецца {0} с з запытаных {1} с. Каб змясцілася больш, павялічце кэш у памяці ў наладах.",
    ),
    ("Open Settings", "Адкрыць налады"),
    (
        "Wait for buffering to finish for smooth start.",
        "Каб прагляд пачаўся плаўна, дачакайцеся завяршэння буферызацыі.",
    ),
    ("Buffering progress", "Ход буферызацыі"),
    ("Still loading the torrent…", "Торэнт яшчэ загружаецца…"),
    ("Download {b}/s", "Загрузка {0}/s"),
    ("needs {b}/s", "патрэбна {0}/s"),
    ("media rate not known yet", "бітрэйт пакуль невядомы"),
    ("↓ {b}/s torrent download", "↓ {0}/s загрузка торэнта"),
    (
        "server buffer {} / {} target",
        "буфер сервера {0} / мэта {1}",
    ),
    ("server buffer {}", "буфер сервера {0}"),
    ("{b} served", "перададзена {0}"),
    (
        "Server buffer {n} percent of target",
        "Буфер сервера: {0}% ад мэты",
    ),
    ("Slow connection", "Павольнае злучэнне"),
    ("Marginal speed", "Хуткасці ледзь хапае"),
    ("Speed OK", "Хуткасць у норме"),
    (
        "Connection too slow for smooth playback",
        "Хуткасці злучэння не хапае для плаўнага прайгравання",
    ),
    (
        "No peers found yet, so nothing is downloading. Check the DHT and port settings.",
        "Піраў пакуль не знойдзена, таму нічога не загружаецца. Праверце налады DHT і порта.",
    ),
    (
        "No peers yet, so nothing downloads.",
        "Піраў пакуль няма, таму нічога не загружаецца.",
    ),
    ("Check settings", "Праверыць налады"),
    ("File {n}", "Файл {0}"),
    ("Reader paused", "Чытанне прыпынена"),
    ("Stalled", "Няма даных"),
    ("Waiting", "Чаканне"),
    ("Serving", "Перадача"),
    ("Playback link for {}", "Спасылка для прайгравання: {0}"),
    ("Playback link", "Спасылка для прайгравання"),
    (
        "Show the playback link",
        "Паказаць спасылку для прайгравання",
    ),
    (
        "Stream statistics temporarily unavailable.",
        "Статыстыка патоку часова недаступная.",
    ),
    ("Stop buffering {}", "Спыніць буферызацыю: {0}"),
    ("Stop buffering", "Спыніць буферызацыю"),
    ("Stop", "Спыніць"),
    ("Copy link for {}", "Скапіяваць спасылку: {0}"),
    // Adding.
    (
        "Magnet link, info hash or .torrent link",
        "Magnet-спасылка, інфа-хэш або спасылка на .torrent",
    ),
    ("or", "або"),
    ("Upload a .torrent file", "Загрузіць файл .torrent"),
    (
        "Title and artwork (optional)",
        "Назва і вокладка (неабавязкова)",
    ),
    (
        "Defaults to the torrent name",
        "Прадвызначана — імя торэнта",
    ),
    (
        "Could not get its details from peers. Add it again later, or upload the .torrent file.",
        "Не ўдалося атрымаць звесткі ад піраў. Дадайце торэнт пазней або загрузіце файл .torrent.",
    ),
    (
        "Fetching details from peers…",
        "Атрыманне звестак ад піраў…",
    ),
    (
        "Could not read the upload form.",
        "Не ўдалося прачытаць форму загрузкі.",
    ),
    ("Torrent added.", "Торэнт дададзены."),
    (
        "Torrent already registered.",
        "Гэты торэнт ужо ў бібліятэцы.",
    ),
    (
        "Still fetching the torrent's details from peers. It appears in the library when they arrive.",
        "Звесткі пра торэнт яшчэ загружаюцца ад піраў. Калі яны паступяць, торэнт з’явіцца ў бібліятэцы.",
    ),
    (
        "This file is not a valid .torrent file.",
        "Няправільны фармат файла .torrent.",
    ),
    (
        "Enter a magnet link, a 40-character info hash or a link to a .torrent file, or choose a .torrent file (not both).",
        "Увядзіце magnet-спасылку, інфа-хэш з 40 сімвалаў ці спасылку на файл .torrent або выберыце файл .torrent. Выкарыстоўвайце толькі адзін спосаб.",
    ),
    (
        "Could not download a .torrent file from that link. Check it opens, or download it and choose the file.",
        "Не ўдалося спампаваць файл .torrent па гэтай спасылцы. Праверце, ці адкрываецца яна, або спампуйце файл і выберыце яго.",
    ),
    (
        "Choose a category from the list.",
        "Выберыце катэгорыю са спіса.",
    ),
    (
        "Could not read the upload. A .torrent file can be at most 16 MiB.",
        "Не ўдалося прачытаць загружаны файл. Максімальны памер файла .torrent — 16 MiB.",
    ),
    (
        "The server is busy. Try again in a moment.",
        "Сервер заняты. Паўтарыце спробу крыху пазней.",
    ),
    (
        "No peer sent the torrent's details in time. Try again later, or upload the .torrent file.",
        "Ніводзін пір не даслаў звесткі пра торэнт своечасова. Паўтарыце спробу пазней або загрузіце файл .torrent.",
    ),
    (
        "Could not get the torrent's details from peers. Try again later, or upload the .torrent file.",
        "Не ўдалося атрымаць звесткі пра торэнт ад піраў. Паўтарыце спробу пазней або загрузіце файл .torrent.",
    ),
    (
        "This torrent's pieces are too large for the server's memory limit. Raise the cache size in Settings.",
        "Часткі гэтага торэнта завялікія для ліміту памяці сервера. Павялічце памер кэша ў наладах.",
    ),
    (
        "Could not forget where it stopped. Try again.",
        "Не ўдалося выдаліць пазіцыю прагляду. Паўтарыце спробу.",
    ),
    (
        "Could not read the edit form.",
        "Не ўдалося прачытаць форму рэдагавання.",
    ),
    ("Torrent details saved.", "Звесткі пра торэнт захаваны."),
    ("Torrent removed.", "Торэнт выдалены."),
    ("Torrents removed.", "Торэнты выдалены."),
    ("This file is empty.", "Гэты файл пусты."),
    (
        "This file is no longer in the torrent.",
        "Гэтага файла больш няма ў торэнце.",
    ),
    ("This torrent was removed.", "Гэты торэнт выдалены."),
    (
        "Buffering could not start. The link still plays.",
        "Не ўдалося пачаць буферызацыю. Спасылка для прайгравання па-ранейшаму працуе.",
    ),
    // Settings.
    ("Settings sections", "Раздзелы налад"),
    ("Playback", "Прайграванне"),
    ("Network &amp; cache", "Сетка і кэш"),
    ("Security &amp; access", "Бяспека і доступ"),
    ("About", "Пра праграму"),
    ("Version", "Версія"),
    ("Commit", "Каміт"),
    ("Commit date", "Дата каміту"),
    ("Recent stops", "Апошнія спыненні"),
    ("Recent warnings", "Апошнія папярэджанні"),
    ("Previous run", "Папярэдні запуск"),
    ("not recorded", "няма даных"),
    ("License", "Ліцэнзія"),
    ("Privacy", "Прыватнасць"),
    (
        "The developers collect no personal data.",
        "Распрацоўшчыкі не збіраюць персанальных даных.",
    ),
    ("Donate", "Падтрымаць праект"),
    (
        "seedpipe is free. Donations pay for development time and test devices.",
        "seedpipe бясплатны. Ахвяраванні ідуць на аплату працы распрацоўшчыкаў і набыццё прылад для тэставання.",
    ),
    ("Ways to donate", "Як падтрымаць праект"),
    ("Updates", "Абнаўленні"),
    ("is available.", "даступны."),
    ("Up to date.", "Усталявана апошняя версія."),
    ("Not checked yet.", "Праверкі яшчэ не было."),
    (
        "Off. Turn it on in",
        "Праверка выключана. Уключыце яе ў раздзеле",
    ),
    ("Off.", "Праверка выключана."),
    (
        "cannot send HTTP over the configured network path: {}",
        "немагчыма адправіць HTTP-запыт праз наладжаны сеткавы маршрут: {0}",
    ),
    ("Checked just now.", "Праверана толькі што."),
    (
        "Checked {n} minute ago.",
        "Праверана {0} {0:хвіліну|хвіліны|хвілін} таму.",
    ),
    (
        "Checked {n} minutes ago.",
        "Праверана {0} {0:хвіліну|хвіліны|хвілін} таму.",
    ),
    (
        "Checked {n} hour ago.",
        "Праверана {0} {0:гадзіну|гадзіны|гадзін} таму.",
    ),
    (
        "Checked {n} hours ago.",
        "Праверана {0} {0:гадзіну|гадзіны|гадзін} таму.",
    ),
    (
        "Checked {n} day ago.",
        "Праверана {0} {0:дзень|дні|дзён} таму.",
    ),
    (
        "Checked {n} days ago.",
        "Праверана {0} {0:дзень|дні|дзён} таму.",
    ),
    (
        "The last check failed: {}",
        "Апошняя праверка не ўдалася: {0t}",
    ),
    // Why an update check failed (update.rs).
    (
        "GitHub did not answer in time",
        "GitHub не адказаў своечасова",
    ),
    (
        "GitHub could not be reached",
        "Не ўдалося звязацца з GitHub",
    ),
    ("GitHub answered {n}", "GitHub адказаў кодам {0}"),
    ("GitHub's answer is too large", "Адказ GitHub завялікі"),
    ("GitHub's answer was cut off", "Адказ GitHub перарваўся"),
    (
        "GitHub's answer names no release",
        "У адказе GitHub не пазначаны выпуск",
    ),
    ("Live", "Адразу"),
    ("applies right away", "ужываецца адразу"),
    ("Restart", "Перазапуск"),
    ("set when the daemon starts", "задаецца пры запуску дэмана"),
    ("Set at launch", "Зададзена пры запуску"),
    ("fixed by a launch option", "замацавана параметрам запуску"),
    (
        "Engine settings that apply when it starts.",
        "Налады рухавіка, якія ўжываюцца пры яго запуску.",
    ),
    ("Playback address", "Адрас прайгравання"),
    (
        "The HTTP(S) address your player can reach. Leave blank to use the default.",
        "Адрас HTTP(S), даступны вашаму плэеру. Пакіньце поле пустым, каб выкарыстоўваць прадвызначаны адрас.",
    ),
    ("Signed-link lifetime", "Тэрмін дзеяння падпісанай спасылкі"),
    ("minutes", "хвілін"),
    ("{n} minutes", "{0} {0:хвіліна|хвіліны|хвілін}"),
    (
        "Up to {n} minutes. Applies when token authentication is enabled.",
        "Да {0} хвілін. Дзейнічае, калі ўключана аўтэнтыфікацыя праз токен.",
    ),
    ("Buffer before play", "Буфер перад прайграваннем"),
    (
        "How much video to load before the player opens. Auto waits just long enough for your connection: a few seconds when it is fast, longer when it is slow. Off starts at once but may pause early.",
        "Колькі відэа загрузіць да адкрыцця плэера. У рэжыме «Аўта» час чакання залежыць ад хуткасці злучэння. Пры хуткім злучэнні дастаткова некалькіх секунд, пры павольным трэба пачакаць даўжэй. У рэжыме «Выкл.» прайграванне пачынаецца адразу, але ў пачатку магчымыя паўзы.",
    ),
    ("Auto", "Аўта"),
    ("{n} s", "{0} с"),
    ("Save playback settings", "Захаваць налады прайгравання"),
    (
        "Changes apply to newly generated console links and are saved across restarts.",
        "Змены дзейнічаюць для новых спасылак кансолі і захоўваюцца пасля перазапуску.",
    ),
    (
        "Changes apply to newly generated console links and reset when the daemon restarts.",
        "Змены дзейнічаюць для новых спасылак кансолі і скідаюцца пры перазапуску дэмана.",
    ),
    (
        "Link lifetime must be between 1 and {n} minutes.",
        "Тэрмін дзеяння спасылкі мусіць быць ад 1 да {0} хвілін.",
    ),
    (
        "Buffer before play must be Auto or between 0 and {n} seconds.",
        "Для буфера перад прайграваннем выберыце «Аўта» або задайце ад 0 да {0} секунд.",
    ),
    (
        "Enter an HTTP(S) origin with no path, query, credentials or fragment.",
        "Увядзіце адрас HTTP(S) без шляху, параметраў запыту, уліковых даных і фрагмента.",
    ),
    ("Playback settings saved.", "Налады прайгравання захаваны."),
    (
        "Could not read the settings form.",
        "Не ўдалося прачытаць форму налад.",
    ),
    ("Network access", "Сеткавы доступ"),
    ("Server URL for web apps:", "Адрас сервера для вэб-праграм:"),
    ("Open HTTPS settings", "Адкрыць налады праз HTTPS"),
    ("HTTPS is off.", "HTTPS выключаны."),
    (
        "HTTPS is off. Open the console again from the TV’s Phone screen.",
        "HTTPS выключаны. Адкрыйце кансоль зноў з экрана «Тэлефон» на тэлевізары.",
    ),
    (
        "Certificate expires {} (UTC).",
        "Сертыфікат дзейнічае да {0} (UTC).",
    ),
    (
        "This page came over plain HTTP, so it does not take a private key. Use Network access in the TV app’s Settings, or open the HTTPS settings once HTTPS is on.",
        "Гэтая старонка адкрыта праз звычайны HTTP, таму яна не прымае закрыты ключ. Адкрыйце «Сеткавы доступ» у наладах праграмы на тэлевізары або, калі ўключыце HTTPS, адкрыйце налады праз HTTPS.",
    ),
    ("Enable HTTPS", "Уключыць HTTPS"),
    ("Certificate hostname", "Імя хоста ў сертыфікаце"),
    ("HTTPS port", "Порт HTTPS"),
    ("Certificate chain (PEM)", "Ланцужок сертыфікатаў (PEM)"),
    ("Private key (PEM)", "Закрыты ключ (PEM)"),
    (
        "Import both PEM files to install or replace the certificate. Leave both blank to keep the current certificate.",
        "Каб усталяваць або замяніць сертыфікат, імпартуйце абодва файлы PEM. Каб пакінуць бягучы сертыфікат, пакіньце абодва палі пустымі.",
    ),
    (
        "Allowed web origins, one per line",
        "Дазволеныя вэб-адрасы, па адным у радку",
    ),
    ("Save network settings", "Захаваць налады сеткі"),
    ("Network settings saved.", "Налады сеткі захаваны."),
    (
        "Use PEM files encoded as text.",
        "Выкарыстоўвайце файлы PEM у тэкставым фармаце.",
    ),
    ("Management token is", "Токен кіравання"),
    ("on", "ўключаны"),
    ("off", "выключаны"),
    (
        ". Sign-in is required and playback links are signed and expire.",
        ". Патрабуецца ўваход. Спасылкі для прайгравання падпісваюцца і маюць абмежаваны тэрмін дзеяння.",
    ),
    (
        ". Anyone who can reach this console can manage it; links do not expire. Start the daemon with",
        ". Кожны, хто можа адкрыць гэту кансоль, можа ёю кіраваць. Спасылкі дзейнічаюць бестэрмінова. Запусціце дэман з параметрам",
    ),
    ("to require sign-in.", "для абавязковага ўваходу."),
    (
        "Sign-ins survive restarts until the token changes.",
        "Сеансы захоўваюцца пасля перазапуску да змены токена.",
    ),
    (
        "Sign-ins end when the daemon restarts.",
        "Сеансы завяршаюцца пры перазапуску дэмана.",
    ),
    (
        "Open to devices on your local network (IP addresses only), with sign-in. {}",
        "Даступная прыладам у вашай лакальнай сетцы толькі па IP-адрасах. Патрабуецца ўваход. {0t}",
    ),
    (
        "This computer only (loopback), with sign-in. {}",
        "Толькі гэты камп’ютар (loopback). Патрабуецца ўваход. {0t}",
    ),
    (
        "This computer only (loopback).",
        "Толькі гэты камп’ютар (loopback).",
    ),
    (
        "Yes. Torrents, resume positions and these settings survive restarts.",
        "Так. Торэнты, пазіцыі прагляду і гэтыя налады захоўваюцца пасля перазапуску.",
    ),
    (
        "No. Persistence is off, so the library and these settings reset when the daemon restarts.",
        "Не. Захаванне выключана, таму пры перазапуску дэмана бібліятэка ачышчаецца, а гэтыя налады скідаюцца.",
    ),
    ("Web console", "Вэб-кансоль"),
    ("Saves library", "Захоўвае бібліятэку"),
    // Engine settings.
    ("Profile:", "Профіль:"),
    (
        ". Leave a number blank to use the default.",
        ". Пакіньце лікавае поле пустым, каб выкарыстоўваць прадвызначанае значэнне.",
    ),
    ("Saved · restart to apply", "Захавана · патрэбны перазапуск"),
    ("{} Set by", "{0t} Зададзена параметрам"),
    ("Set by", "Зададзена параметрам"),
    (
        "at launch, so it cannot be changed here.",
        "пры запуску, таму тут змяніць нельга.",
    ),
    ("Applies at once", "Ужываецца адразу"),
    ("Default: {}", "Прадвызначана: {0t}"),
    ("Running: {}", "Зараз: {0t}"),
    ("Default", "Прадвызначана"),
    ("On", "Укл."),
    ("Off", "Выкл."),
    ("Memory cache for video data", "Кэш відэаданых у памяці"),
    ("{n} MiB (auto)", "{0} MiB (аўта)"),
    (
        "Cache burst while downloading flat out",
        "Пашырэнне кэша пры загрузцы на поўнай хуткасці",
    ),
    (
        "While a stream downloads as fast as peers send, the cache may grow to this in total, then shrinks back about 10 seconds after. Only as far as free memory allows. 0 turns it off.",
        "Падчас загрузкі на поўнай хуткасці кэш можа павялічыцца да гэтага памеру ў межах вольнай памяці. Прыкладна праз 10 секунд пасля заканчэння такой загрузкі кэш вяртаецца да ранейшага памеру. 0 выключае пашырэнне.",
    ),
    (
        "How far ahead seedpipe can buffer. More smooths out slow peers but uses more RAM.",
        "Колькі даных seedpipe можа загрузіць наперад. Большы буфер дапамагае пазбегнуць паўз пры павольнай раздачы, але патрабуе больш аператыўнай памяці.",
    ),
    ("peers", "піраў"),
    (
        "Connected peers to aim for.",
        "Колькі падключаных піраў падтрымліваць.",
    ),
    ("BitTorrent port", "Порт BitTorrent"),
    ("a free port", "вольны порт"),
    (
        "Port peers connect to. 0 or blank picks a free port and keeps it across restarts while it stays free.",
        "Порт для ўваходных злучэнняў з пірамі. Увядзіце 0 або пакіньце поле пустым, каб выбраць вольны порт і захоўваць яго пры перазапусках, пакуль ён вольны.",
    ),
    (
        "Port peers connect to. 0 or blank picks a free port at every start.",
        "Порт для ўваходных злучэнняў з пірамі. Увядзіце 0 або пакіньце поле пустым, каб пры кожным запуску выбіраць вольны порт.",
    ),
    ("not listening", "не прымае злучэнняў"),
    ("seconds", "секунд"),
    (
        "A stream fails after waiting this long for data.",
        "Калі за гэты час даныя не паступяць, паток завершыцца з памылкай.",
    ),
    ("none", "няма"),
    ("Download limit", "Ліміт загрузкі"),
    ("Upload limit", "Ліміт раздачы"),
    (
        "{} 0 for none, else at least {n} KiB/s.",
        "{0t} 0 — без абмежавання, інакш не менш за {1} KiB/s.",
    ),
    (
        "Most seedpipe downloads per second, over all torrents. Blocks a stream needs right away are let through first.",
        "Колькі даных seedpipe можа загрузіць за секунду па ўсіх торэнтах разам. Блокі, патрэбныя патоку неадкладна, маюць прыярытэт.",
    ),
    (
        "Most seedpipe uploads per second, over all torrents.",
        "Колькі даных seedpipe можа раздаць за секунду па ўсіх торэнтах разам.",
    ),
    ("DHT peer discovery", "Пошук піраў праз DHT"),
    ("Find peers without trackers.", "Шукаць піраў без трэкераў."),
    ("Public trackers", "Публічныя трэкеры"),
    (
        "Also ask a built-in list of public trackers for peers. Not while DHT is off, nor for private torrents once their file list is known.",
        "Таксама шукаць піраў праз убудаваны спіс публічных трэкераў. Пошук не працуе пры выключаным DHT і для прыватных торэнтаў, калі ўжо вядомы іх спіс файлаў.",
    ),
    ("UPnP port mapping", "Перанакіраванне порта праз UPnP"),
    (
        "Ask the router to forward the BitTorrent port so more peers can connect to you.",
        "Прасіць маршрутызатар перанакіраваць порт BitTorrent, каб да вас магло падключыцца больш піраў.",
    ),
    (
        "NAT-PMP and PCP port mapping",
        "Перанакіраванне порта праз NAT-PMP і PCP",
    ),
    (
        "Ask the router to forward the BitTorrent port over NAT-PMP or PCP: one small message per hour.",
        "Прасіць маршрутызатар перанакіраваць порт BitTorrent праз NAT-PMP або PCP. Адно кароткае паведамленне на гадзіну.",
    ),
    ("Check for updates", "Правяраць абнаўленні"),
    (
        "Ask GitHub once a day whether a newer seedpipe is out, and say so here and on the TV. Nothing is downloaded or installed.",
        "Раз на дзень правяраць на GitHub, ці выйшла новая версія seedpipe, і паведамляць пра яе тут і на тэлевізары. Нічога не спампоўваецца і не ўсталёўваецца.",
    ),
    (
        "Persistence is off, so these settings cannot be saved. Use launch options instead.",
        "Захаванне выключана, таму захаваць гэтыя налады немагчыма. Выкарыстоўвайце параметры запуску.",
    ),
    (
        "Saved on this device. They apply when the engine restarts; restarting stops playback for a few seconds.",
        "Захоўваюцца на гэтай прыладзе. Ужываюцца пры перазапуску рухавіка. Перазапуск перарывае прайграванне на некалькі секунд.",
    ),
    (
        "Saved with the library. Launch options win over saved values. Restart seedpipe to apply.",
        "Захоўваюцца разам з бібліятэкай. Параметры запуску маюць перавагу над захаванымі значэннямі. Перазапусціце seedpipe, каб ужыць змены.",
    ),
    ("The port was set by", "Порт зададзены параметрам"),
    (
        "at launch: change it there, or use 0 for a free one, and restart seedpipe.",
        "пры запуску. Змяніце яго там або ўвядзіце 0 для выбару вольнага порта і перазапусціце seedpipe.",
    ),
    (
        "Choose another port, or 0 for a free one, and restart.",
        "Выберыце іншы порт або ўвядзіце 0 для выбару вольнага порта і перазапусціце праграму.",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0) and the DHT. {}",
        "Не ўдалося заняць ні порт BitTorrent {0} ({1}), ні іншы порт. Піры не могуць падключыцца да seedpipe. Ён па-ранейшаму сам усталёўвае злучэнні праз TCP і шукае піраў праз трэкеры (паведамляючы ім порт 0) і DHT. {2t}",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0). {}",
        "Не ўдалося заняць ні порт BitTorrent {0} ({1}), ні іншы порт. Піры не могуць падключыцца да seedpipe. Ён па-ранейшаму сам усталёўвае злучэнні праз TCP і шукае піраў праз трэкеры (паведамляючы ім порт 0). {2t}",
    ),
    (
        "BitTorrent port {} could not be bound ({}), so seedpipe listens on port {} until it restarts. Peers can still connect in, but a router forward or firewall rule for port {} does not reach it. {}",
        "Не ўдалося заняць порт BitTorrent {0} ({1}), таму да перазапуску seedpipe прымае злучэнні на порце {2}. Піры і далей могуць падключацца, але перанакіраванне на маршрутызатары або правіла сеткавага экрана для порта {3} на гэты порт не дзейнічае. {4t}",
    ),
    ("Save for next start", "Захаваць для наступнага запуску"),
    ("Save and restart", "Захаваць і перазапусціць"),
    (
        "Saved. Restarting the engine; this page reloads in a few seconds.",
        "Захавана. Рухавік перазапускаецца. Старонка абновіцца праз некалькі секунд.",
    ),
    (
        "Saved. A restart is already under way; restart again in a few seconds to apply this change.",
        "Захавана. Перазапуск ужо ідзе. Каб ужыць гэту змену, перазапусціце яшчэ раз праз некалькі секунд.",
    ),
    (
        "Saved. Restart the engine to apply.",
        "Захавана. Перазапусціце рухавік, каб ужыць змены.",
    ),
    (
        "Saved. Restart seedpipe to apply.",
        "Захавана. Перазапусціце seedpipe, каб ужыць змены.",
    ),
    ("{} must be a whole number.", "{0t}: патрэбны цэлы лік."),
    (
        "BitTorrent port (0 to 65535)",
        "Порт BitTorrent (ад 0 да 65535)",
    ),
];
