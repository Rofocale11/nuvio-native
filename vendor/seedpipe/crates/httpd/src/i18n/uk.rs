//! English → Ukrainian. Keys are the English as it reaches the viewer (HTML
//! entities kept, whitespace single); `{}` captures text, put back as `{0}`,
//! `{1}`, … or as a plural form, `{0:one|few|many}`. Patterns are tried in
//! order, so a narrower one comes before a wider one. Units (MiB, KiB/s) stay
//! as they are.

/// API problems: their HTTP status titles and details.
pub(super) const API: &[(&str, &str)] = &[
    ("Bad Request", "Некоректний запит"),
    ("Unauthorized", "Потрібна авторизація"),
    ("Forbidden", "Доступ заборонено"),
    ("Not Found", "Не знайдено"),
    ("Method Not Allowed", "Метод не дозволено"),
    ("Conflict", "Конфлікт"),
    ("Payload Too Large", "Завеликий запит"),
    ("Unsupported Media Type", "Непідтримуваний тип даних"),
    ("Range Not Satisfiable", "Запитаний діапазон недоступний"),
    ("Unprocessable Entity", "Неможливо обробити дані"),
    ("Too Many Requests", "Забагато запитів"),
    ("Internal Server Error", "Внутрішня помилка сервера"),
    ("Not Implemented", "Не реалізовано"),
    ("Bad Gateway", "Помилка шлюзу"),
    ("Service Unavailable", "Сервіс недоступний"),
    ("Gateway Timeout", "Шлюз не відповів вчасно"),
    ("Request failed", "Запит не виконано"),
    ("torrent not found", "торент не знайдено"),
    ("file not found", "файл не знайдено"),
    ("the torrent is not loaded", "торент не завантажено"),
    (
        "the torrent is asleep or closing",
        "торент у режимі сну або закривається",
    ),
    (
        "the torrent is busy; retry shortly",
        "торент зайнятий. Повторіть спробу трохи згодом",
    ),
    (
        "the torrent is loading or busy; retry",
        "торент завантажується або зайнятий. Повторіть спробу",
    ),
    (
        "torrent status temporarily unavailable",
        "стан торента тимчасово недоступний",
    ),
    (
        "too many clients are reading events; retry later",
        "забагато клієнтів читають події. Повторіть спробу пізніше",
    ),
    (
        "expected a v1 magnet, info hash, http(s) link to a .torrent file, or torrent body",
        "очікується magnet-посилання v1, інфохеш, http(s)-посилання на файл .torrent або тіло торента",
    ),
    (
        "category must be movie, series, music, other or none",
        "допустимі значення category — movie, series, music, other або none",
    ),
    (
        "limit must be a whole number (at most 100 are returned)",
        "limit має бути цілим числом (повертається не більше ніж 100 результатів)",
    ),
    (
        "send a JSON object with valid category or artwork fields",
        "надішліть об’єкт JSON із коректними полями категорії (category) або оформлення",
    ),
    (
        "Titles must be at most 512 bytes without control characters. URLs must be absolute HTTP(S) URLs without credentials and at most 2048 bytes.",
        "Назви мають бути без керівних символів, довжиною до 512 байтів. Використовуйте абсолютні URL-адреси HTTP(S) довжиною до 2048 байтів без облікових даних.",
    ),
    (
        "torrent details could not be saved; retry",
        "не вдалося зберегти відомості про торент. Повторіть спробу",
    ),
    (
        "no magnet add is running or recently failed for this info hash",
        "для цього інфохешу немає активних або нещодавно невдалих спроб додати торент за magnet-посиланням",
    ),
    (
        "torrent removal could not be committed; retry",
        "не вдалося завершити видалення торента. Повторіть спробу",
    ),
    (
        "four pieces of this torrent exceed the server's payload memory limit (the cache size, or 256 MiB if larger)",
        "чотири частини цього торента перевищують ліміт пам’яті сервера для даних (більше з двох значень — розмір кешу або 256 MiB)",
    ),
    (
        "torrent metadata is still resolving or registration is temporarily unavailable; retry",
        "метадані торента ще завантажуються або реєстрація тимчасово недоступна. Повторіть спробу",
    ),
    (
        "no peer sent the torrent's metadata within the metadata timeout; try again later or upload the .torrent file",
        "жоден пір не надіслав метадані торента вчасно. Повторіть спробу пізніше або надішліть файл .torrent",
    ),
    (
        "the torrent's metadata could not be fetched from peers; try again later or upload the .torrent file",
        "не вдалося отримати метадані торента від пірів. Повторіть спробу пізніше або надішліть файл .torrent",
    ),
    (
        "the torrent file is not valid BitTorrent v1 metainfo",
        "метадані у файлі торента не відповідають формату BitTorrent v1",
    ),
    (
        "the add was cancelled before the torrent's metadata arrived",
        "додавання скасовано до отримання метаданих торента",
    ),
    (
        "adding the torrent failed unexpectedly; see the server log",
        "під час додавання торента сталася неочікувана помилка. Перегляньте журнал сервера",
    ),
    (
        "could not read the torrent request body or it exceeds the request limit",
        "не вдалося прочитати тіло запиту на додавання торента або його розмір перевищує ліміт",
    ),
    (
        "use application/json, application/x-bittorrent or multipart/form-data",
        "використовуйте application/json, application/x-bittorrent або multipart/form-data",
    ),
    (
        "send Content-Type: application/json",
        "надішліть заголовок Content-Type: application/json",
    ),
    (
        "send Content-Type: application/json (the body may be empty)",
        "надішліть заголовок Content-Type: application/json (тіло може бути порожнім)",
    ),
    (
        "send a JSON object with link and optional file, start_bytes, prebuffer_seconds (0 or more, or \"auto\"), ttl_seconds and wait_seconds (0 to 120)",
        "надішліть об’єкт JSON із полем link і необов’язковими полями file, start_bytes, prebuffer_seconds (0 або більше чи «auto»), ttl_seconds і wait_seconds (від 0 до 120)",
    ),
    (
        "send a JSON object with optional file and ttl_seconds",
        "надішліть об’єкт JSON із необов’язковими полями file і ttl_seconds",
    ),
    (
        "send a JSON object with position_ms and an optional duration_ms, in milliseconds",
        "надішліть об’єкт JSON із полем position_ms і необов’язковим полем duration_ms у мілісекундах",
    ),
    (
        "send no body or a JSON object with optional start_bytes (below the file size) and seconds (non-negative, or \"auto\")",
        "надішліть запит без тіла або об’єкт JSON із необов’язковими полями start_bytes (менше за розмір файлу) і seconds (невід’ємне число або «auto»)",
    ),
    (
        "send no body or a JSON object",
        "надішліть запит без тіла або об’єкт JSON",
    ),
    (
        "ttl_seconds must be between 1 and 43200",
        "значення ttl_seconds має бути від 1 до 43200",
    ),
    (
        "no prebuffer session for this file",
        "для цього файлу немає сеансу попередньої буферизації",
    ),
    (
        "the torrent already has four prebuffer sessions of callers' own; cancel one or wait for one to end",
        "клієнти вже запустили чотири сеанси попередньої буферизації для цього торента. Скасуйте один із них або дочекайтеся його завершення",
    ),
    (
        "resume positions are kept only with persistence on",
        "позиції відтворення зберігаються лише за ввімкненого збереження даних",
    ),
    (
        "the store could not save the resume position; retry",
        "не вдалося зберегти позицію відтворення у сховищі. Повторіть спробу",
    ),
    (
        "sort is hash, name, added or size; order is asc or desc; limit is 1 to 500; cursor must come from X-Next-Cursor of the same sort and order",
        "для sort вкажіть hash, name, added або size, для order — asc або desc, для limit — від 1 до 500. Візьміть cursor із X-Next-Cursor для тих самих значень sort і order",
    ),
    (
        "send a JSON object with only cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib and update_check",
        "надішліть об’єкт JSON лише з полями cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib і update_check",
    ),
    (
        "Persistence is off, so engine settings cannot be saved.",
        "Збереження даних вимкнено, тому налаштування рушія неможливо зберегти.",
    ),
    (
        "Could not save the settings. Try again.",
        "Не вдалося зберегти налаштування. Повторіть спробу.",
    ),
    (
        "this host cannot restart the engine; restart seedpipe instead",
        "на цьому хості неможливо перезапустити рушій. Перезапустіть seedpipe",
    ),
    (
        "this host manages the server's lifecycle; stop it there",
        "запуском і зупинкою сервера керує хост. Зупиніть сервер на ньому",
    ),
    (
        "the server could not generate a pairing code",
        "серверу не вдалося створити код сполучення",
    ),
    (
        "use a loopback connection or authenticated HTTPS for management",
        "для керування використовуйте локальне з’єднання (loopback) або HTTPS з автентифікацією",
    ),
    (
        "access was denied; wait before asking again",
        "у доступі відмовлено. Зачекайте, перш ніж запитувати знову",
    ),
    (
        "the last access request from this device still waits for an answer; wait a few seconds before asking again",
        "останній запит доступу з цього пристрою ще чекає на відповідь. Зачекайте кілька секунд, перш ніж запитувати знову",
    ),
    (
        "too many apps are asking for access; answer them or wait a few minutes",
        "забагато застосунків запитують доступ. Дайте відповідь або зачекайте кілька хвилин",
    ),
    (
        "the server could not make an access request",
        "серверу не вдалося створити запит на доступ",
    ),
    (
        "this access request has expired or was already answered; ask again",
        "термін дії запиту на доступ минув або на нього вже відповіли. Надішліть новий запит",
    ),
    (
        "this request has expired or was already answered",
        "термін дії запиту минув або на нього вже відповіли",
    ),
    (
        "send a small JSON object as the API reference describes",
        "надішліть невеликий об’єкт JSON, як описано в довідці API",
    ),
    (
        "the pairing code is wrong, used or expired; issue a new one",
        "код сполучення хибний, уже використаний або прострочений. Створіть новий",
    ),
    (
        "wait a second before trying another code",
        "зачекайте секунду, перш ніж спробувати інший код",
    ),
    (
        "wait a second before trying another token",
        "зачекайте секунду, перш ніж спробувати інший токен",
    ),
    (
        "a valid Seedpipe credential is required",
        "потрібні чинні облікові дані Seedpipe",
    ),
    (
        "without a token, torrents are added only through localhost or a loopback address; set a token to use another",
        "без токена додавати торенти можна лише через localhost або адресу зворотного зв’язку. Щоб використати іншу адресу, задайте токен",
    ),
    (
        "cross-site requests cannot change this server without a token",
        "міжсайтові запити без токена не можуть змінювати дані на цьому сервері",
    ),
    (
        "without a token, the API answers only to localhost or an IP address; set a token to use a host name",
        "без токена API відповідає лише на запити до localhost або IP-адреси. Щоб використовувати ім’я хоста, задайте токен",
    ),
    (
        "without a token, playback answers only to IP addresses, localhost, local names and names allowed with --allow-host",
        "без токена відтворення доступне лише за IP-адресами, через localhost, за локальними іменами та іменами, дозволеними параметром --allow-host",
    ),
    (
        "too many .torrent fetches at once; try again",
        "одночасно завантажується забагато файлів .torrent. Повторіть спробу",
    ),
    (
        "fetching .torrent files is shut down",
        "завантаження файлів .torrent зупинено",
    ),
    (
        "no HTTP client for .torrent links",
        "немає HTTP-клієнта для посилань на файли .torrent",
    ),
    (
        "this server cannot fetch .torrent links over its configured network path",
        "сервер не може завантажити файл .torrent за посиланням через налаштований мережевий маршрут",
    ),
    (
        "the .torrent link did not answer in time",
        "час очікування відповіді за посиланням на файл .torrent минув",
    ),
    (
        "the .torrent link could not be reached",
        "не вдалося відкрити посилання на файл .torrent",
    ),
    (
        "the .torrent link redirected nowhere",
        "переспрямування за посиланням на файл .torrent не містить адреси",
    ),
    (
        "the .torrent link made too many redirects, or one off HTTP",
        "посилання на файл .torrent має забагато переспрямувань або веде за межі HTTP",
    ),
    (
        "the .torrent link answered with an error status",
        "у відповідь на запит за посиланням на файл .torrent отримано код помилки",
    ),
    (
        "the .torrent link is larger than a .torrent file can be (16 MiB)",
        "розмір даних за посиланням перевищує ліміт для файлу .torrent (16 MiB)",
    ),
    (
        "the .torrent download was cut short",
        "завантаження файлу .torrent перервано",
    ),
    (
        "the .torrent link did not answer with a .torrent file",
        "за посиланням не отримано файл .torrent",
    ),
    (
        "the torrent failed; remove it and add it again",
        "сталася помилка торента. Видаліть його й додайте знову",
    ),
    // Engine settings that fail validation (EngineSettings::validate).
    (
        "{} must be between {} and {}.",
        "{0t} — значення має бути від {1} до {2t}.",
    ),
    ("Memory cache", "Кеш у пам’яті"),
    ("Cache burst", "Тимчасове розширення кешу"),
    (
        "Cache burst (0 for off)",
        "Тимчасове розширення кешу (0 — вимкнути)",
    ),
    ("Peers per torrent", "Кількість пірів на торент"),
    ("Stall timeout", "Час очікування даних"),
    (
        "Download limit (0 for none)",
        "Обмеження швидкості завантаження (0 — без обмежень)",
    ),
    (
        "Upload limit (0 for none)",
        "Обмеження швидкості віддачі (0 — без обмежень)",
    ),
    ("{n} seconds", "{0} {0:секунда|секунди|секунд}"),
    // Network access (network_access.rs), which the console shows too.
    (
        "Network access settings are open only to apps on this device.",
        "Лише застосунки на цьому пристрої можуть налаштовувати мережевий доступ.",
    ),
    (
        "Network access settings are unavailable.",
        "Неможливо відкрити налаштування мережевого доступу.",
    ),
    (
        "The certificate has expired. Import a new one.",
        "Термін дії сертифіката минув. Імпортуйте новий.",
    ),
    (
        "The certificate is not valid yet. Check the date on this device.",
        "Сертифікат ще не набув чинності. Перевірте дату на цьому пристрої.",
    ),
    (
        "Could not read the saved network settings.",
        "Не вдалося прочитати збережені налаштування мережі.",
    ),
    (
        "Could not apply the network settings.",
        "Не вдалося застосувати налаштування мережі.",
    ),
    (
        "Could not save the network settings.",
        "Не вдалося зберегти налаштування мережі.",
    ),
    (
        "Could not listen on HTTPS port {n} ({}).",
        "Не вдалося відкрити порт HTTPS {0} ({1}).",
    ),
    (
        "Enter an HTTPS port from 1 to 65535.",
        "Введіть номер порту HTTPS від 1 до 65535.",
    ),
    (
        "Enter a hostname or IP address without a port.",
        "Введіть ім’я хоста або IP-адресу без порту.",
    ),
    (
        "Enter at most {n} web origins.",
        "Кількість вебадрес не має перевищувати {0}.",
    ),
    (
        "Enter exact web origins for HTTPS. Wildcards are unavailable.",
        "Введіть точні вебадреси для HTTPS. Символи підстановки не підтримуються.",
    ),
    (
        "Import both the certificate chain and its private key.",
        "Імпортуйте ланцюжок сертифікатів і відповідний закритий ключ.",
    ),
    (
        "Each PEM file must be at most 64 KiB.",
        "Розмір кожного файлу PEM не має перевищувати 64 KiB.",
    ),
    (
        "Could not read the PEM certificate chain.",
        "Не вдалося прочитати ланцюжок сертифікатів PEM.",
    ),
    (
        "Import a PEM certificate chain to enable HTTPS.",
        "Щоб увімкнути HTTPS, імпортуйте ланцюжок сертифікатів PEM.",
    ),
    (
        "Enter a valid HTTPS hostname.",
        "Введіть коректне ім’я хоста HTTPS.",
    ),
    (
        "Could not read the leaf certificate.",
        "Не вдалося прочитати кінцевий сертифікат.",
    ),
    (
        "The certificate does not cover this hostname.",
        "Сертифікат не охоплює це ім’я хоста.",
    ),
    (
        "Enter the hostname if the certificate does not have a single non-wildcard DNS name.",
        "Введіть ім’я хоста, якщо сертифікат не містить рівно одного DNS-імені без символів підстановки.",
    ),
    (
        "Import an unencrypted PEM private key.",
        "Імпортуйте незашифрований закритий ключ PEM.",
    ),
    (
        "The private key does not match the certificate or uses an unsupported algorithm.",
        "Закритий ключ не відповідає сертифікату або використовує непідтримуваний алгоритм.",
    ),
];

/// The web console.
#[cfg(feature = "web-ui")]
pub(super) const UI: &[(&str, &str)] = &[
    // Page titles (translated only whole) and the frame.
    ("Library · seedpipe", "Бібліотека · seedpipe"),
    ("Settings · seedpipe", "Налаштування · seedpipe"),
    ("Sign in · seedpipe", "Вхід · seedpipe"),
    ("Skip to content", "Перейти до вмісту"),
    ("Main navigation", "Головна навігація"),
    ("Library", "Бібліотека"),
    ("Settings", "Налаштування"),
    ("API reference", "Довідка API"),
    ("Sign out", "Вийти"),
    ("Language", "Мова"),
    // Access requests.
    ("asks for access.", "запитує доступ."),
    (
        "Allow it only if you asked for it and it shows the number",
        "Надавайте доступ лише тоді, коли ви самі надіслали запит і застосунок показує число",
    ),
    (
        "It can then manage torrents and settings.",
        "Тоді застосунок зможе керувати торентами й налаштуваннями.",
    ),
    (
        "This also turns on Control from network: any device on this network that has the token can then manage seedpipe. The token travels unencrypted, so allow it only on a network you trust.",
        "Це також увімкне «Керування з мережі». Керувати seedpipe зможе будь-який пристрій у цій мережі, що має токен. Токен передається без шифрування, тому надавайте доступ лише в мережі, якій довіряєте.",
    ),
    ("Don't allow", "Не дозволяти"),
    ("Allow", "Дозволити"),
    ("Access allowed.", "Доступ надано."),
    (
        "Access allowed. Control from network is on now.",
        "Доступ надано. Керування з мережі тепер увімкнено.",
    ),
    ("Access denied.", "У доступі відмовлено."),
    (
        "This request has expired or was already answered.",
        "Термін дії запиту минув або на нього вже відповіли.",
    ),
    // Sign-in.
    ("Sign in to seedpipe", "Вхід у seedpipe"),
    ("Management token", "Токен керування"),
    (
        "Shown on your TV under Phone, or set with",
        "Токен можна знайти на телевізорі в розділі «Телефон» або задати параметром",
    ),
    ("on the daemon.", "під час запуску демона."),
    ("Sign in", "Увійти"),
    ("Or a pairing code", "Або код сполучення"),
    (
        "Scan the QR code that",
        "Відскануйте QR-код, який виводить команда",
    ),
    (
        "prints, or type its code. A code works once, for five minutes.",
        "або введіть код вручну. Код одноразовий і діє п’ять хвилин.",
    ),
    ("Pair this device", "Підключити цей пристрій"),
    (
        "The management token was rejected.",
        "Токен керування відхилено.",
    ),
    (
        "The pairing code was rejected: it is wrong, used or expired. Run seedpipe pair for a new one.",
        "Код сполучення відхилено. Він хибний, уже використаний або прострочений. Щоб отримати новий, виконайте команду seedpipe pair.",
    ),
    (
        "Too many sign-in attempts from this device. Wait a moment and try again.",
        "Забагато спроб входу з цього пристрою. Трохи зачекайте й повторіть спробу.",
    ),
    // The library page.
    ("Now streaming", "Активні потоки"),
    ("Paste link", "Вставити посилання"),
    ("Add torrent", "Додати торент"),
    ("Adding torrent…", "Додавання торента…"),
    (
        "Live updates stopped, so this page may be out of date.",
        "Оновлення в реальному часі припинилися, тому дані на сторінці можуть бути застарілими.",
    ),
    ("Reload", "Оновити"),
    ("is out.", "уже вийшов."),
    ("What's new", "Що нового"),
    (
        "Update it the way you installed it; on the TV, Settings &gt; About &gt; Check for updates installs it or names the file to install.",
        "Оновіть застосунок тим самим способом, яким його встановили. На телевізорі виберіть «Налаштування &gt; Про застосунок &gt; Перевірити наявність оновлень». Застосунок встановить оновлення або покаже назву файлу для встановлення.",
    ),
    ("Dismiss", "Приховати"),
    ("Drop a", "Перетягніть файл"),
    ("file anywhere or", "будь-куди або"),
    ("choose one", "виберіть його"),
    (
        ", or paste a magnet link with",
        ", або вставте magnet-посилання клавішами",
    ),
    ("Search torrents", "Пошук торентів"),
    (
        "Title, torrent name or info hash",
        "Назва, ім’я торента або інфохеш",
    ),
    ("Sort", "Сортування"),
    ("Apply", "Застосувати"),
    ("Filter by category", "Фільтр за категорією"),
    ("All", "Усі"),
    ("No category", "Без категорії"),
    ("Movie", "Фільм"),
    ("Series", "Серіал"),
    ("Music", "Музика"),
    ("Other", "Інше"),
    ("Newest first", "Спочатку найновіші"),
    ("Name", "Назва"),
    ("Largest first", "Спочатку найбільші"),
    ("Files", "Файли"),
    (
        "Playlist link (.m3u)",
        "Посилання на список відтворення (.m3u)",
    ),
    ("Copy magnet link", "Копіювати magnet-посилання"),
    ("Description page", "Сторінка з описом"),
    ("Edit details", "Змінити відомості"),
    ("Debug report", "Діагностичний звіт"),
    ("Remove…", "Видалити…"),
    ("Close add torrent", "Закрити вікно додавання торента"),
    ("Close", "Закрити"),
    ("Close dialog", "Закрити діалогове вікно"),
    ("Loading…", "Завантаження…"),
    (
        "Could not load this. Check the connection, then close this and try again.",
        "Не вдалося завантажити дані. Перевірте з’єднання, закрийте вікно й повторіть спробу.",
    ),
    (
        "The server refused that request (",
        "Сервер відхилив запит (",
    ),
    (
        "). Reload the page and try again.",
        "). Оновіть сторінку й повторіть спробу.",
    ),
    (
        "Could not reach Seedpipe. Check the connection and try again.",
        "Не вдалося з’єднатися із Seedpipe. Перевірте з’єднання й повторіть спробу.",
    ),
    ("No torrents yet", "Поки що немає торентів"),
    (
        "Add a magnet link, info hash or .torrent file to get started.",
        "Щоб розпочати, додайте magnet-посилання, інфохеш або файл .torrent.",
    ),
    (
        "No torrents match your filters.",
        "Жоден торент не відповідає вашим фільтрам.",
    ),
    ("Clear filters", "Скинути фільтри"),
    ("{n} torrents", "{0} {0:торент|торенти|торентів}"),
    ("{n} torrent", "{0} {0:торент|торенти|торентів}"),
    ("{n} seeders", "{0} {0:сід|сіди|сідів}"),
    ("{n} seeder", "{0} {0:сід|сіди|сідів}"),
    ("{n} peers", "{0} {0:пір|піри|пірів}"),
    ("New", "Нове"),
    ("Continue watching", "Продовжити перегляд"),
    (", play from the start", ", відтворити з початку"),
    (
        "Removed from Continue watching.",
        "Вилучено з розділу «Продовжити перегляд».",
    ),
    // Card states.
    ("Playing", "Відтворюється"),
    (
        "A player is streaming from this torrent.",
        "Програвач отримує потік із цього торента.",
    ),
    ("Buffering", "Буферизація"),
    (
        "Getting the start of a file ready to play.",
        "Початок файлу готується до відтворення.",
    ),
    ("Slow", "Повільно"),
    (
        "The download is slower than the video needs.",
        "Швидкість завантаження недостатня для відтворення відео.",
    ),
    ("Idle", "Неактивний"),
    (
        "Resting to save resources. It wakes when you press play.",
        "Торент призупинено для економії ресурсів. Він активується, коли ви почнете відтворення.",
    ),
    ("Looking for peers", "Пошук пірів"),
    (
        "Loaded, but no peers are connected yet, so nothing can download.",
        "Торент завантажено, але ще немає підключених пірів, тому дані не надходять.",
    ),
    ("Ready to play", "Готовий до відтворення"),
    (
        "Loaded and connected to the swarm.",
        "Торент завантажено й підключено до рою.",
    ),
    ("Not started", "Не запущено"),
    (
        "Temporary · removed when idle",
        "Тимчасовий · видалиться в разі бездіяльності",
    ),
    (
        "Not saved in the library and saves no positions: removed 5 minutes after nothing plays from it. Keep saves it.",
        "Торент не зберігається в бібліотеці й не запам’ятовує позицій відтворення. Через 5 хвилин без відтворення його буде видалено. Щоб зберегти торент, натисніть «Залишити».",
    ),
    ("Keep", "Залишити"),
    ("Kept in the library.", "Торент залишено в бібліотеці."),
    ("Could not keep the torrent", "Не вдалося залишити торент"),
    (
        "Saved in the library. It starts when you press play.",
        "Збережено в бібліотеці. Торент запуститься, коли ви почнете відтворення.",
    ),
    // Card and file controls.
    (
        "Resume or start over {}",
        "Продовжити або почати спочатку — {0}",
    ),
    (
        "Choose a file to play from {}",
        "Вибрати файл для відтворення з торента «{0}»",
    ),
    (
        "Copy stream link for {}",
        "Копіювати посилання на потік «{0}»",
    ),
    (
        "Copy playlist link for {}",
        "Копіювати посилання на список відтворення «{0}»",
    ),
    ("Copy stream link", "Копіювати посилання на потік"),
    (
        "Copy playlist link",
        "Копіювати посилання на список відтворення",
    ),
    ("More actions for {}", "Інші дії з «{0}»"),
    ("Watch in browser: {}", "Дивитися «{0}» у браузері"),
    ("Watch in browser", "Дивитися в браузері"),
    ("Start over {}", "Відтворити «{0}» з початку"),
    ("Start over", "З початку"),
    ("Resume {n}, {}", "Продовжити «{1}» з {0}"),
    ("Resume {n}", "Продовжити з {0}"),
    ("Play all", "Відтворити все"),
    ("Play {}", "Відтворити «{0}»"),
    ("Play", "Відтворити"),
    ("Forget where it stopped", "Забути позицію відтворення"),
    (
        "Forget where {} stopped",
        "Забути позицію відтворення «{0}»",
    ),
    ("Watched", "Переглянуто"),
    ("Stopped at {n} of {n}", "Зупинено на {0} із {1}"),
    ("Stopped at {n}", "Зупинено на {0}"),
    ("Watched to about {n}%", "Переглянуто приблизно {0}%"),
    ("Other files", "Інші файли"),
    ("Subtitles:", "Субтитри:"),
    ("Stream link: {}", "Посилання на потік: {0}"),
    ("Stream link", "Посилання на потік"),
    // The torrent's page and the player.
    ("Peers", "Піри"),
    (
        "{n} connected, {n} seeding, {n} known",
        "підключено — {0}, роздають — {1}, відомо — {2}",
    ),
    ("Playlist (.m3u)", "Список відтворення (.m3u)"),
    ("Size", "Розмір"),
    ("{b} in {n} files", "{0}, {1} {1:файл|файли|файлів}"),
    ("{b} in {n} file", "{0}, {1} {1:файл|файли|файлів}"),
    ("Added", "Додано"),
    ("Info hash", "Інфохеш"),
    ("Magnet link", "Magnet-посилання"),
    ("Back to the library", "До бібліотеки"),
    ("No debug report", "Немає діагностичного звіту"),
    ("Not in the library", "Немає в бібліотеці"),
    (
        "This torrent is not in the library. It may have been removed.",
        "Цього торента немає в бібліотеці. Можливо, його видалили.",
    ),
    (
        "This torrent is not in the library.",
        "Цього торента немає в бібліотеці.",
    ),
    ("Cannot play this here", "Тут неможливо відтворити цей файл"),
    (
        "Browsers play MP4, WebM and Ogg video and common audio files. Open the torrent's page for a stream link to use in an app.",
        "Браузери відтворюють відео у форматах MP4, WebM і Ogg та поширені аудіофайли. На сторінці торента можна отримати посилання на потік для відтворення в застосунку.",
    ),
    (
        "This torrent is not loaded right now, so there is no report. Play something from it, then try again.",
        "Торент зараз не завантажено, тому звіту немає. Запустіть відтворення будь-якого файлу з торента й повторіть спробу.",
    ),
    (
        "The torrent is busy. Go back and try again in a moment.",
        "Торент зайнятий. Поверніться назад і повторіть спробу трохи згодом.",
    ),
    ("Resumes at", "Відтворення продовжиться з"),
    (
        ". If your player starts at the beginning, jump to {}.",
        ". Якщо відтворення почнеться з першої секунди, перейдіть до {0}.",
    ),
    (
        "This browser cannot play it here.",
        "Цей браузер не може відтворити файл тут.",
    ),
    ("Open the stream", "Відкрити потік"),
    (
        "Not playing, or no sound? Some codecs play only in an app such as VLC: give it the",
        "Файл не відтворюється або немає звуку? Деякі кодеки доступні лише в окремих застосунках, як-от VLC. Відкрийте в такому застосунку",
    ),
    ("stream link", "посилання на потік"),
    // Dialogs.
    ("Edit torrent details", "Змінити відомості про торент"),
    ("Category", "Категорія"),
    ("Title", "Назва"),
    ("Original title", "Оригінальна назва"),
    ("Optional", "Необов’язково"),
    ("Poster URL", "URL постера"),
    ("Poster preview", "Попередній перегляд постера"),
    ("Description URL", "URL опису"),
    ("Save details", "Зберегти відомості"),
    ("Saving…", "Збереження…"),
    ("Cancel", "Скасувати"),
    ("Remove", "Видалити"),
    (
        "? Any open streams for this torrent will stop.",
        "? Усі відкриті потоки цього торента зупиняться.",
    ),
    ("Remove torrent", "Видалити торент"),
    ("Remove all", "Видалити всі"),
    (
        "Remove {n} torrents?",
        "Видалити {0} {0:торент|торенти|торентів}?",
    ),
    (
        "Remove {n} torrent?",
        "Видалити {0} {0:торент|торенти|торентів}?",
    ),
    (
        "Any open streams for these torrents will stop.",
        "Усі відкриті потоки цих торентів зупиняться.",
    ),
    ("no trackers", "немає трекерів"),
    ("{n} trackers", "{0} {0:трекер|трекери|трекерів}"),
    ("1 tracker", "1 трекер"),
    (
        "This browser could not copy automatically. The link is selected: press",
        "Браузеру не вдалося автоматично скопіювати посилання. Його вже виділено. Натисніть",
    ),
    (
        ", or long-press it on a phone.",
        ", а на телефоні натисніть і утримуйте посилання.",
    ),
    ("Copy again", "Копіювати знову"),
    ("Magnet link copied.", "Magnet-посилання скопійовано."),
    (
        "Selected. Copy it with your keyboard.",
        "Виділено. Скопіюйте за допомогою клавіатури.",
    ),
    ("Stream URL for your player", "URL потоку для програвача"),
    (
        "Playlist URL for your player",
        "URL списку відтворення для програвача",
    ),
    ("M3U playlist", "Список відтворення M3U"),
    (
        "This link works on this device. For another device, set a reachable playback address in",
        "Це посилання працює на цьому пристрої. Для іншого пристрою вкажіть доступну йому адресу відтворення в розділі",
    ),
    (
        "Expires in {n} hours.",
        "Термін дії сплине через {0} {0:годину|години|годин}.",
    ),
    (
        "Expires in {n} hour.",
        "Термін дії сплине через {0} {0:годину|години|годин}.",
    ),
    (
        "Expires in {n} minutes.",
        "Термін дії сплине через {0} {0:хвилину|хвилини|хвилин}.",
    ),
    (
        "Expires in {n} minute.",
        "Термін дії сплине через {0} {0:хвилину|хвилини|хвилин}.",
    ),
    (
        "Expires in {n} seconds.",
        "Термін дії сплине через {0} {0:секунду|секунди|секунд}.",
    ),
    (
        "Expires in {n} second.",
        "Термін дії сплине через {0} {0:секунду|секунди|секунд}.",
    ),
    ("Back to files", "До файлів"),
    ("Share…", "Поділитися…"),
    ("Audio track", "Аудіодоріжка"),
    ("Fullscreen", "На весь екран"),
    ("Next file", "Наступний файл"),
    ("Next:", "Далі:"),
    ("Media player", "Медіапрогравач"),
    ("Movie position", "Позиція у фільмі"),
    ("Mute", "Вимкнути звук"),
    (
        "Open the original stream in an app",
        "Відкрити оригінальний потік у застосунку",
    ),
    ("PiP", "PiP"),
    ("Picture-in-picture", "Зображення в зображенні"),
    ("Playback speed", "Швидкість відтворення"),
    ("Torrent statistics", "Статистика торента"),
    ("Media info", "Відомості про медіафайл"),
    ("Download speed", "Швидкість завантаження"),
    ("Upload speed", "Швидкість віддачі"),
    ("Connected seeders", "Підключені сіди"),
    ("Connected peers", "Підключені піри"),
    ("File size", "Розмір файлу"),
    ("Torrent size", "Розмір торента"),
    ("Downloaded this session", "Завантажено за сеанс"),
    ("Pieces in memory", "Частини в пам’яті"),
    ("File format", "Формат файлу"),
    ("Duration", "Тривалість"),
    ("Resolution", "Роздільна здатність"),
    ("Subtitles off", "Субтитри вимкнено"),
    ("Subtitles", "Субтитри"),
    ("Volume", "Гучність"),
    ("Open in VLC", "Відкрити у VLC"),
    ("Copy link", "Копіювати посилання"),
    ("Link copied.", "Посилання скопійовано."),
    ("Copied ✓", "Скопійовано ✓"),
    (
        "Paste it into your media player’s network stream field.",
        "Вставте його в поле мережевого потоку свого програвача.",
    ),
    // Buffering and stream statistics.
    ("Starting to buffer…", "Початок буферизації…"),
    ("Buffering ended.", "Буферизацію завершено."),
    (
        "Buffered {b} · ready to play.",
        "У буфері {0} · можна відтворювати.",
    ),
    (
        "Buffering {n}% · {b} of {b}",
        "Буферизація {0}% · {1} із {2}",
    ),
    ("Buffering {n}%", "Буферизація {0}%"),
    ("{b} of {b}", "{0} із {1}"),
    ("about {n} s left", "залишилося близько {0} с"),
    ("Auto: {n} s", "Авто: {0} с"),
    ("Auto: measuring", "Авто: вимірювання"),
    (
        "Memory holds {n} s of the {n} s asked. A larger Memory cache in Settings holds more.",
        "У пам’яті вміщується {0} с із запитаних {1} с. Щоб умістити більше, збільште в налаштуваннях значення «Кеш відеоданих у пам’яті».",
    ),
    ("Open Settings", "Відкрити налаштування"),
    (
        "Wait for buffering to finish for smooth start.",
        "Щоб відтворення почалося плавно, дочекайтеся завершення буферизації.",
    ),
    ("Buffering progress", "Перебіг буферизації"),
    ("Still loading the torrent…", "Торент ще завантажується…"),
    ("Download {b}/s", "Завантаження {0}/s"),
    ("needs {b}/s", "потрібно {0}/s"),
    ("media rate not known yet", "бітрейт поки що невідомий"),
    ("↓ {b}/s torrent download", "↓ {0}/s завантаження торента"),
    (
        "server buffer {} / {} target",
        "буфер сервера {0} / ціль {1}",
    ),
    ("server buffer {}", "буфер сервера {0}"),
    ("{b} served", "передано {0}"),
    (
        "Server buffer {n} percent of target",
        "Буфер сервера заповнено на {0}% від цілі",
    ),
    ("Slow connection", "Повільне з’єднання"),
    ("Marginal speed", "Швидкість на межі"),
    ("Speed OK", "Швидкість достатня"),
    (
        "Connection too slow for smooth playback",
        "З’єднання надто повільне для плавного відтворення",
    ),
    (
        "No peers found yet, so nothing is downloading. Check the DHT and port settings.",
        "Пірів ще не знайдено, тому дані не завантажуються. Перевірте налаштування DHT і порту.",
    ),
    (
        "No peers yet, so nothing downloads.",
        "Пірів ще немає, тому дані не завантажуються.",
    ),
    ("Check settings", "Перевірити налаштування"),
    ("File {n}", "Файл {0}"),
    ("Reader paused", "Читання призупинено"),
    ("Stalled", "Дані не надходять"),
    ("Waiting", "Очікування"),
    ("Serving", "Передавання"),
    ("Playback link for {}", "Посилання для відтворення «{0}»"),
    ("Playback link", "Посилання для відтворення"),
    (
        "Show the playback link",
        "Показати посилання для відтворення",
    ),
    (
        "Stream statistics temporarily unavailable.",
        "Статистика потоку тимчасово недоступна.",
    ),
    ("Stop buffering {}", "Зупинити буферизацію «{0}»"),
    ("Stop buffering", "Зупинити буферизацію"),
    ("Stop", "Зупинити"),
    ("Copy link for {}", "Копіювати посилання на «{0}»"),
    // Adding.
    (
        "Magnet link, info hash or .torrent link",
        "Magnet-посилання, інфохеш або посилання на файл .torrent",
    ),
    ("or", "або"),
    ("Upload a .torrent file", "Надіслати файл .torrent"),
    (
        "Title and artwork (optional)",
        "Назва й оформлення (необов’язково)",
    ),
    (
        "Defaults to the torrent name",
        "Типово використовується назва торента",
    ),
    (
        "Could not get its details from peers. Add it again later, or upload the .torrent file.",
        "Не вдалося отримати відомості від пірів. Додайте торент пізніше або надішліть файл .torrent.",
    ),
    (
        "Fetching details from peers…",
        "Отримання відомостей від пірів…",
    ),
    (
        "Could not read the upload form.",
        "Не вдалося прочитати форму надсилання файлу.",
    ),
    ("Torrent added.", "Торент додано."),
    ("Torrent already registered.", "Торент уже зареєстровано."),
    (
        "Still fetching the torrent's details from peers. It appears in the library when they arrive.",
        "Ще триває отримання відомостей про торент від пірів. Щойно вони надійдуть, торент з’явиться в бібліотеці.",
    ),
    (
        "This file is not a valid .torrent file.",
        "Це некоректний файл .torrent.",
    ),
    (
        "Enter a magnet link, a 40-character info hash or a link to a .torrent file, or choose a .torrent file (not both).",
        "Введіть magnet-посилання, інфохеш із 40 символів чи посилання на файл .torrent або виберіть файл .torrent. Скористайтеся лише одним способом.",
    ),
    (
        "Could not download a .torrent file from that link. Check it opens, or download it and choose the file.",
        "Не вдалося завантажити файл .torrent за цим посиланням. Перевірте, чи воно відкривається, або завантажте файл самостійно й виберіть його.",
    ),
    (
        "Choose a category from the list.",
        "Виберіть категорію зі списку.",
    ),
    (
        "Could not read the upload. A .torrent file can be at most 16 MiB.",
        "Не вдалося прочитати надісланий файл. Розмір файлу .torrent не має перевищувати 16 MiB.",
    ),
    (
        "The server is busy. Try again in a moment.",
        "Сервер зайнятий. Повторіть спробу трохи згодом.",
    ),
    (
        "No peer sent the torrent's details in time. Try again later, or upload the .torrent file.",
        "Жоден пір не надіслав відомості про торент вчасно. Повторіть спробу пізніше або надішліть файл .torrent.",
    ),
    (
        "Could not get the torrent's details from peers. Try again later, or upload the .torrent file.",
        "Не вдалося отримати відомості про торент від пірів. Повторіть спробу пізніше або надішліть файл .torrent.",
    ),
    (
        "This torrent's pieces are too large for the server's memory limit. Raise the cache size in Settings.",
        "Частини цього торента завеликі для наявного ліміту пам’яті сервера. Збільште розмір кешу в налаштуваннях.",
    ),
    (
        "Could not forget where it stopped. Try again.",
        "Не вдалося скинути позицію відтворення. Повторіть спробу.",
    ),
    (
        "Could not read the edit form.",
        "Не вдалося прочитати форму редагування.",
    ),
    ("Torrent details saved.", "Відомості про торент збережено."),
    ("Torrent removed.", "Торент видалено."),
    ("Torrents removed.", "Торенти видалено."),
    ("This file is empty.", "Цей файл порожній."),
    (
        "This file is no longer in the torrent.",
        "Цього файлу більше немає в торенті.",
    ),
    ("This torrent was removed.", "Цей торент видалено."),
    (
        "Buffering could not start. The link still plays.",
        "Не вдалося розпочати буферизацію. Відтворення за посиланням усе ще доступне.",
    ),
    // Settings.
    ("Settings sections", "Розділи налаштувань"),
    ("Playback", "Відтворення"),
    ("Network &amp; cache", "Мережа й кеш"),
    ("Security &amp; access", "Безпека й доступ"),
    ("About", "Про застосунок"),
    ("Version", "Версія"),
    ("Commit", "Коміт"),
    ("Commit date", "Дата коміту"),
    ("Recent stops", "Останні зупинки"),
    ("Recent warnings", "Останні попередження"),
    ("Previous run", "Попередній запуск"),
    ("not recorded", "не записано"),
    ("License", "Ліцензія"),
    ("Privacy", "Конфіденційність"),
    (
        "The developers collect no personal data.",
        "Розробники не збирають персональних даних.",
    ),
    ("Donate", "Підтримати"),
    (
        "seedpipe is free. Donations pay for development time and test devices.",
        "seedpipe безкоштовний. Пожертви покривають витрати на розробку та пристрої для тестування.",
    ),
    ("Ways to donate", "Як підтримати"),
    ("Updates", "Оновлення"),
    ("is available.", "уже доступний."),
    ("Up to date.", "Установлено останню версію."),
    ("Not checked yet.", "Ще не перевірено."),
    ("Off. Turn it on in", "Вимкнено. Увімкніть у розділі"),
    ("Off.", "Вимкнено."),
    (
        "cannot send HTTP over the configured network path: {}",
        "не вдалося надіслати HTTP-запит через налаштований мережевий маршрут — {0}",
    ),
    ("Checked just now.", "Щойно перевірено."),
    (
        "Checked {n} minute ago.",
        "Перевірено {0} {0:хвилину|хвилини|хвилин} тому.",
    ),
    (
        "Checked {n} minutes ago.",
        "Перевірено {0} {0:хвилину|хвилини|хвилин} тому.",
    ),
    (
        "Checked {n} hour ago.",
        "Перевірено {0} {0:годину|години|годин} тому.",
    ),
    (
        "Checked {n} hours ago.",
        "Перевірено {0} {0:годину|години|годин} тому.",
    ),
    (
        "Checked {n} day ago.",
        "Перевірено {0} {0:день|дні|днів} тому.",
    ),
    (
        "Checked {n} days ago.",
        "Перевірено {0} {0:день|дні|днів} тому.",
    ),
    (
        "The last check failed: {}",
        "Остання перевірка завершилася помилкою — {0t}",
    ),
    // Why an update check failed (update.rs).
    ("GitHub did not answer in time", "GitHub не відповів вчасно"),
    (
        "GitHub could not be reached",
        "не вдалося з’єднатися з GitHub",
    ),
    ("GitHub answered {n}", "GitHub повернув код {0}"),
    ("GitHub's answer is too large", "відповідь GitHub завелика"),
    (
        "GitHub's answer was cut off",
        "відповідь GitHub надійшла не повністю",
    ),
    (
        "GitHub's answer names no release",
        "у відповіді GitHub немає назви випуску",
    ),
    ("Live", "Одразу"),
    ("applies right away", "застосовується відразу"),
    ("Restart", "Перезапуск"),
    (
        "set when the daemon starts",
        "задається під час запуску демона",
    ),
    ("Set at launch", "Задано під час запуску"),
    (
        "fixed by a launch option",
        "визначається параметром запуску",
    ),
    (
        "Engine settings that apply when it starts.",
        "Налаштування рушія, що застосовуються під час його запуску.",
    ),
    ("Playback address", "Адреса відтворення"),
    (
        "The HTTP(S) address your player can reach. Leave blank to use the default.",
        "Адреса HTTP(S), доступна вашому програвачу. Залиште поле порожнім, щоб використовувати типову адресу.",
    ),
    ("Signed-link lifetime", "Термін дії підписаного посилання"),
    ("minutes", "хвилин"),
    ("{n} minutes", "{0} {0:хвилина|хвилини|хвилин}"),
    (
        "Up to {n} minutes. Applies when token authentication is enabled.",
        "До {0} хвилин. Діє, коли ввімкнено автентифікацію за токеном.",
    ),
    ("Buffer before play", "Буфер перед відтворенням"),
    (
        "How much video to load before the player opens. Auto waits just long enough for your connection: a few seconds when it is fast, longer when it is slow. Off starts at once but may pause early.",
        "Скільки відео завантажити перед відкриттям програвача. У режимі «Авто» час очікування залежить від з’єднання. За швидкого з’єднання це кілька секунд, за повільного — довше. Якщо вимкнути буферизацію, відтворення почнеться одразу, але невдовзі може призупинитися.",
    ),
    ("Auto", "Авто"),
    ("{n} s", "{0} с"),
    (
        "Save playback settings",
        "Зберегти налаштування відтворення",
    ),
    (
        "Changes apply to newly generated console links and are saved across restarts.",
        "Зміни діють для нових посилань, створених у консолі, і зберігаються після перезапуску.",
    ),
    (
        "Changes apply to newly generated console links and reset when the daemon restarts.",
        "Зміни діють для нових посилань, створених у консолі, і скидаються під час перезапуску демона.",
    ),
    (
        "Link lifetime must be between 1 and {n} minutes.",
        "Термін дії посилання має становити від 1 до {0} хвилин.",
    ),
    (
        "Buffer before play must be Auto or between 0 and {n} seconds.",
        "Для буфера перед відтворенням виберіть «Авто» або вкажіть від 0 до {0} секунд.",
    ),
    (
        "Enter an HTTP(S) origin with no path, query, credentials or fragment.",
        "Введіть адресу HTTP(S) без шляху, рядка запиту, облікових даних і фрагмента.",
    ),
    (
        "Playback settings saved.",
        "Налаштування відтворення збережено.",
    ),
    (
        "Could not read the settings form.",
        "Не вдалося прочитати форму налаштувань.",
    ),
    ("Network access", "Мережевий доступ"),
    (
        "Server URL for web apps:",
        "URL сервера для вебзастосунків:",
    ),
    ("Open HTTPS settings", "Відкрити налаштування HTTPS"),
    ("HTTPS is off.", "HTTPS вимкнено."),
    (
        "HTTPS is off. Open the console again from the TV’s Phone screen.",
        "HTTPS вимкнено. Знову відкрийте консоль з екрана «Телефон» на телевізорі.",
    ),
    (
        "Certificate expires {} (UTC).",
        "Сертифікат чинний до {0} (UTC).",
    ),
    (
        "This page came over plain HTTP, so it does not take a private key. Use Network access in the TV app’s Settings, or open the HTTPS settings once HTTPS is on.",
        "Цю сторінку відкрито через незахищений HTTP, тому вона не приймає закритий ключ. Скористайтеся розділом «Мережевий доступ» у налаштуваннях застосунку на телевізорі або відкрийте налаштування HTTPS після його ввімкнення.",
    ),
    ("Enable HTTPS", "Увімкнути HTTPS"),
    ("Certificate hostname", "Ім’я хоста в сертифікаті"),
    ("HTTPS port", "Порт HTTPS"),
    ("Certificate chain (PEM)", "Ланцюжок сертифікатів (PEM)"),
    ("Private key (PEM)", "Закритий ключ (PEM)"),
    (
        "Import both PEM files to install or replace the certificate. Leave both blank to keep the current certificate.",
        "Щоб установити або замінити сертифікат, імпортуйте обидва файли PEM. Щоб зберегти поточний сертифікат, залиште обидва поля порожніми.",
    ),
    (
        "Allowed web origins, one per line",
        "Дозволені вебадреси, по одній у рядку",
    ),
    ("Save network settings", "Зберегти налаштування мережі"),
    ("Network settings saved.", "Налаштування мережі збережено."),
    (
        "Use PEM files encoded as text.",
        "Використовуйте файли PEM у текстовому форматі.",
    ),
    ("Management token is", "Токен керування"),
    ("on", "увімкнено"),
    ("off", "вимкнено"),
    (
        ". Sign-in is required and playback links are signed and expire.",
        ". Потрібно ввійти. Посилання для відтворення підписуються й мають обмежений термін дії.",
    ),
    (
        ". Anyone who can reach this console can manage it; links do not expire. Start the daemon with",
        ". Кожен, хто має доступ до цієї консолі, може керувати нею. Посилання діють безстроково. Запустіть демон із параметром",
    ),
    ("to require sign-in.", "для обов’язкового входу."),
    (
        "Sign-ins survive restarts until the token changes.",
        "Сеанси зберігаються після перезапуску до зміни токена.",
    ),
    (
        "Sign-ins end when the daemon restarts.",
        "Сеанси завершуються під час перезапуску демона.",
    ),
    (
        "Open to devices on your local network (IP addresses only), with sign-in. {}",
        "Доступ із пристроїв локальної мережі лише за IP-адресами. Потрібно ввійти. {0t}",
    ),
    (
        "This computer only (loopback), with sign-in. {}",
        "Лише з цього комп’ютера (loopback). Потрібно ввійти. {0t}",
    ),
    (
        "This computer only (loopback).",
        "Лише з цього комп’ютера (loopback).",
    ),
    (
        "Yes. Torrents, resume positions and these settings survive restarts.",
        "Так. Торенти, позиції відтворення й ці налаштування зберігаються після перезапуску.",
    ),
    (
        "No. Persistence is off, so the library and these settings reset when the daemon restarts.",
        "Ні. Збереження даних вимкнено, тому бібліотека й ці налаштування скидаються під час перезапуску демона.",
    ),
    ("Web console", "Вебконсоль"),
    ("Saves library", "Збереження бібліотеки"),
    // Engine settings.
    ("Profile:", "Профіль:"),
    (
        ". Leave a number blank to use the default.",
        ". Залиште числове поле порожнім, щоб використовувати типове значення.",
    ),
    (
        "Saved · restart to apply",
        "Збережено · потрібен перезапуск",
    ),
    ("{} Set by", "{0t} Задано параметром"),
    ("Set by", "Задано параметром"),
    (
        "at launch, so it cannot be changed here.",
        "під час запуску, тому тут змінити не можна.",
    ),
    ("Applies at once", "Застосовується відразу"),
    ("Default: {}", "Типово: {0t}"),
    ("Running: {}", "Поточне значення: {0t}"),
    ("Default", "Типове значення"),
    ("On", "Увімк."),
    ("Off", "Вимк."),
    ("Memory cache for video data", "Кеш відеоданих у пам’яті"),
    ("{n} MiB (auto)", "{0} MiB (авто)"),
    (
        "Cache burst while downloading flat out",
        "Розширення кешу під час завантаження на повній швидкості",
    ),
    (
        "While a stream downloads as fast as peers send, the cache may grow to this in total, then shrinks back about 10 seconds after. Only as far as free memory allows. 0 turns it off.",
        "Коли потік завантажується з максимальною швидкістю віддачі пірів, кеш може зрости до вказаного розміру, якщо вистачає вільної пам’яті. Приблизно через 10 секунд після цього він повертається до звичайного розміру. 0 вимикає розширення.",
    ),
    (
        "How far ahead seedpipe can buffer. More smooths out slow peers but uses more RAM.",
        "Скільки даних seedpipe може завантажити наперед. Більший кеш допомагає уникати пауз за повільної віддачі пірів, але потребує більше оперативної пам’яті.",
    ),
    ("peers", "пірів"),
    (
        "Connected peers to aim for.",
        "Бажана кількість підключених пірів.",
    ),
    ("BitTorrent port", "Порт BitTorrent"),
    ("a free port", "вільний порт"),
    (
        "Port peers connect to. 0 or blank picks a free port and keeps it across restarts while it stays free.",
        "Порт для підключення пірів. Укажіть 0 або залиште поле порожнім, щоб вибрати вільний порт автоматично. Після перезапуску він зберігатиметься, доки буде вільним.",
    ),
    (
        "Port peers connect to. 0 or blank picks a free port at every start.",
        "Порт для підключення пірів. Укажіть 0 або залиште поле порожнім, щоб під час кожного запуску автоматично вибирати вільний порт.",
    ),
    ("not listening", "порт не прослуховується"),
    ("seconds", "секунд"),
    (
        "A stream fails after waiting this long for data.",
        "Якщо за цей час дані не надійдуть, потік завершиться з помилкою.",
    ),
    ("none", "без обмежень"),
    ("Download limit", "Обмеження швидкості завантаження"),
    ("Upload limit", "Обмеження швидкості віддачі"),
    (
        "{} 0 for none, else at least {n} KiB/s.",
        "{0t} 0 — без обмежень, інакше щонайменше {1} KiB/s.",
    ),
    (
        "Most seedpipe downloads per second, over all torrents. Blocks a stream needs right away are let through first.",
        "Максимальна сумарна швидкість завантаження для всіх торентів у seedpipe. Пріоритет мають блоки, потрібні для негайного відтворення.",
    ),
    (
        "Most seedpipe uploads per second, over all torrents.",
        "Максимальна сумарна швидкість віддачі для всіх торентів у seedpipe.",
    ),
    ("DHT peer discovery", "Пошук пірів через DHT"),
    ("Find peers without trackers.", "Шукати пірів без трекерів."),
    ("Public trackers", "Публічні трекери"),
    (
        "Also ask a built-in list of public trackers for peers. Not while DHT is off, nor for private torrents once their file list is known.",
        "Також шукати пірів за вбудованим списком публічних трекерів. Пошук не працює, коли DHT вимкнено, а також для приватних торентів після отримання списку файлів.",
    ),
    ("UPnP port mapping", "Перенаправлення порту через UPnP"),
    (
        "Ask the router to forward the BitTorrent port so more peers can connect to you.",
        "Надіслати маршрутизатору запит на перенаправлення порту BitTorrent, щоб до вас могло підключитися більше пірів.",
    ),
    (
        "NAT-PMP and PCP port mapping",
        "Перенаправлення порту через NAT-PMP і PCP",
    ),
    (
        "Ask the router to forward the BitTorrent port over NAT-PMP or PCP: one small message per hour.",
        "Надсилати маршрутизатору запит на перенаправлення порту BitTorrent через NAT-PMP або PCP — одне коротке повідомлення на годину.",
    ),
    ("Check for updates", "Перевіряти наявність оновлень"),
    (
        "Ask GitHub once a day whether a newer seedpipe is out, and say so here and on the TV. Nothing is downloaded or installed.",
        "Раз на день перевіряти на GitHub, чи є нова версія seedpipe, і повідомляти про неї тут і на телевізорі. Нічого не завантажується й не встановлюється.",
    ),
    (
        "Persistence is off, so these settings cannot be saved. Use launch options instead.",
        "Збереження даних вимкнено, тому ці налаштування неможливо зберегти. Використовуйте параметри запуску.",
    ),
    (
        "Saved on this device. They apply when the engine restarts; restarting stops playback for a few seconds.",
        "Збережено на цьому пристрої. Зміни набудуть чинності після перезапуску рушія. Відтворення перерветься на кілька секунд.",
    ),
    (
        "Saved with the library. Launch options win over saved values. Restart seedpipe to apply.",
        "Збережено разом із бібліотекою. Параметри запуску мають перевагу над збереженими значеннями. Щоб застосувати зміни, перезапустіть seedpipe.",
    ),
    ("The port was set by", "Порт задано параметром"),
    (
        "at launch: change it there, or use 0 for a free one, and restart seedpipe.",
        "під час запуску. Змініть його значення або вкажіть 0 для вибору вільного порту й перезапустіть seedpipe.",
    ),
    (
        "Choose another port, or 0 for a free one, and restart.",
        "Виберіть інший порт або вкажіть 0 для вибору вільного порту й перезапустіть застосунок.",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0) and the DHT. {}",
        "Не вдалося відкрити ні порт BitTorrent {0} ({1}), ні будь-який інший. Піри не можуть підключитися до seedpipe. Проте seedpipe і далі встановлює вихідні з’єднання через TCP і шукає пірів через трекери (оголошуючи порт 0) та DHT. {2t}",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0). {}",
        "Не вдалося відкрити ні порт BitTorrent {0} ({1}), ні будь-який інший. Піри не можуть підключитися до seedpipe. Проте seedpipe і далі встановлює вихідні з’єднання через TCP і шукає пірів через трекери (оголошуючи порт 0). {2t}",
    ),
    (
        "BitTorrent port {} could not be bound ({}), so seedpipe listens on port {} until it restarts. Peers can still connect in, but a router forward or firewall rule for port {} does not reach it. {}",
        "Не вдалося відкрити порт BitTorrent {0} ({1}), тому до перезапуску seedpipe прослуховує порт {2}. Піри можуть підключатися, але налаштовані для порту {3} перенаправлення на маршрутизаторі чи правила брандмауера не діють для нового порту. {4t}",
    ),
    ("Save for next start", "Зберегти для наступного запуску"),
    ("Save and restart", "Зберегти й перезапустити"),
    (
        "Saved. Restarting the engine; this page reloads in a few seconds.",
        "Збережено. Рушій перезапускається. Сторінка оновиться за кілька секунд.",
    ),
    (
        "Saved. A restart is already under way; restart again in a few seconds to apply this change.",
        "Збережено. Перезапуск уже триває. Щоб застосувати цю зміну, повторіть перезапуск за кілька секунд.",
    ),
    (
        "Saved. Restart the engine to apply.",
        "Збережено. Щоб застосувати зміни, перезапустіть рушій.",
    ),
    (
        "Saved. Restart seedpipe to apply.",
        "Збережено. Щоб застосувати зміни, перезапустіть seedpipe.",
    ),
    (
        "{} must be a whole number.",
        "{0t} — потрібно ввести ціле число.",
    ),
    (
        "BitTorrent port (0 to 65535)",
        "Порт BitTorrent (від 0 до 65535)",
    ),
];
