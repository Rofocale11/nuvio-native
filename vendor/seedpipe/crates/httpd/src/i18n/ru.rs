//! English → Russian. Keys are the English as it reaches the viewer (HTML
//! entities kept, whitespace single); `{}` captures text, put back as `{0}`,
//! `{1}`, … or as a plural form, `{0:one|few|many}`. Patterns are tried in
//! order, so a narrower one comes before a wider one. Units (MiB, KiB/s) stay
//! as they are.

/// API problems: their HTTP status titles and details.
pub(super) const API: &[(&str, &str)] = &[
    ("Bad Request", "Неверный запрос"),
    ("Unauthorized", "Требуется авторизация"),
    ("Forbidden", "Доступ запрещён"),
    ("Not Found", "Не найдено"),
    ("Method Not Allowed", "Метод не разрешён"),
    ("Conflict", "Конфликт"),
    ("Payload Too Large", "Слишком большой запрос"),
    ("Unsupported Media Type", "Неподдерживаемый тип данных"),
    ("Range Not Satisfiable", "Диапазон недостижим"),
    ("Unprocessable Entity", "Необрабатываемые данные"),
    ("Too Many Requests", "Слишком много запросов"),
    ("Internal Server Error", "Внутренняя ошибка сервера"),
    ("Not Implemented", "Не реализовано"),
    ("Bad Gateway", "Ошибка шлюза"),
    ("Service Unavailable", "Сервис недоступен"),
    ("Gateway Timeout", "Шлюз не ответил вовремя"),
    ("Request failed", "Запрос не выполнен"),
    ("torrent not found", "торрент не найден"),
    ("file not found", "файл не найден"),
    ("the torrent is not loaded", "торрент не загружен"),
    (
        "the torrent is asleep or closing",
        "торрент спит или закрывается",
    ),
    (
        "the torrent is busy; retry shortly",
        "торрент занят; повторите чуть позже",
    ),
    (
        "the torrent is loading or busy; retry",
        "торрент загружается или занят; повторите",
    ),
    (
        "torrent status temporarily unavailable",
        "состояние торрента временно недоступно",
    ),
    (
        "too many clients are reading events; retry later",
        "слишком много клиентов читают события; повторите позже",
    ),
    (
        "expected a v1 magnet, info hash, http(s) link to a .torrent file, or torrent body",
        "ожидается magnet-ссылка v1, инфо-хеш, http(s)-ссылка на файл .torrent или тело торрента",
    ),
    (
        "category must be movie, series, music, other or none",
        "category должна быть movie, series, music, other или none",
    ),
    (
        "limit must be a whole number (at most 100 are returned)",
        "limit должен быть целым числом (возвращается не больше 100)",
    ),
    (
        "send a JSON object with valid category or artwork fields",
        "отправьте JSON-объект с допустимыми полями category или оформления",
    ),
    (
        "Titles must be at most 512 bytes without control characters. URLs must be absolute HTTP(S) URLs without credentials and at most 2048 bytes.",
        "Названия — не длиннее 512 байт и без управляющих символов. URL — абсолютные HTTP(S)-адреса без учётных данных, не длиннее 2048 байт.",
    ),
    (
        "torrent details could not be saved; retry",
        "не удалось сохранить сведения о торренте; повторите",
    ),
    (
        "no magnet add is running or recently failed for this info hash",
        "для этого инфо-хеша нет идущего или недавно не удавшегося добавления magnet-ссылки",
    ),
    (
        "torrent removal could not be committed; retry",
        "не удалось завершить удаление торрента; повторите",
    ),
    (
        "four pieces of this torrent exceed the server's payload memory limit (the cache size, or 256 MiB if larger)",
        "четыре части этого торрента превышают лимит памяти сервера для данных (размер кэша или 256 MiB, если он больше)",
    ),
    (
        "torrent metadata is still resolving or registration is temporarily unavailable; retry",
        "метаданные торрента ещё получаются или регистрация временно недоступна; повторите",
    ),
    (
        "no peer sent the torrent's metadata within the metadata timeout; try again later or upload the .torrent file",
        "ни один пир не прислал метаданные торрента вовремя; повторите позже или загрузите файл .torrent",
    ),
    (
        "the torrent's metadata could not be fetched from peers; try again later or upload the .torrent file",
        "не удалось получить метаданные торрента от пиров; повторите позже или загрузите файл .torrent",
    ),
    (
        "the torrent file is not valid BitTorrent v1 metainfo",
        "файл торрента не является корректным BitTorrent v1",
    ),
    (
        "the add was cancelled before the torrent's metadata arrived",
        "добавление отменено до получения метаданных торрента",
    ),
    (
        "adding the torrent failed unexpectedly; see the server log",
        "добавление торрента неожиданно не удалось; см. журнал сервера",
    ),
    (
        "could not read the torrent request body or it exceeds the request limit",
        "не удалось прочитать тело запроса торрента, или оно превышает лимит",
    ),
    (
        "use application/json, application/x-bittorrent or multipart/form-data",
        "используйте application/json, application/x-bittorrent или multipart/form-data",
    ),
    (
        "send Content-Type: application/json",
        "отправьте Content-Type: application/json",
    ),
    (
        "send Content-Type: application/json (the body may be empty)",
        "отправьте Content-Type: application/json (тело может быть пустым)",
    ),
    (
        "send a JSON object with link and optional file, start_bytes, prebuffer_seconds (0 or more, or \"auto\"), ttl_seconds and wait_seconds (0 to 120)",
        "отправьте JSON-объект с link и необязательными file, start_bytes, prebuffer_seconds (0 или больше, или «auto»), ttl_seconds и wait_seconds (от 0 до 120)",
    ),
    (
        "send a JSON object with optional file and ttl_seconds",
        "отправьте JSON-объект с необязательными file и ttl_seconds",
    ),
    (
        "send a JSON object with position_ms and an optional duration_ms, in milliseconds",
        "отправьте JSON-объект с position_ms и необязательным duration_ms, в миллисекундах",
    ),
    (
        "send no body or a JSON object with optional start_bytes (below the file size) and seconds (non-negative, or \"auto\")",
        "отправьте пустое тело или JSON-объект с необязательными start_bytes (меньше размера файла) и seconds (неотрицательным, или «auto»)",
    ),
    (
        "send no body or a JSON object",
        "отправьте пустое тело или JSON-объект",
    ),
    (
        "ttl_seconds must be between 1 and 43200",
        "ttl_seconds должен быть от 1 до 43200",
    ),
    (
        "no prebuffer session for this file",
        "для этого файла нет сеанса предварительной буферизации",
    ),
    (
        "the torrent already has four prebuffer sessions of callers' own; cancel one or wait for one to end",
        "у торрента уже четыре сеанса предварительной буферизации от клиентов; отмените один или дождитесь завершения",
    ),
    (
        "resume positions are kept only with persistence on",
        "позиции просмотра хранятся, только когда включено сохранение",
    ),
    (
        "the store could not save the resume position; retry",
        "хранилище не смогло сохранить позицию просмотра; повторите",
    ),
    (
        "sort is hash, name, added or size; order is asc or desc; limit is 1 to 500; cursor must come from X-Next-Cursor of the same sort and order",
        "sort — hash, name, added или size; order — asc или desc; limit — от 1 до 500; cursor должен быть из X-Next-Cursor с той же сортировкой и порядком",
    ),
    (
        "send a JSON object with only cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib and update_check",
        "отправьте JSON-объект только с cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib и update_check",
    ),
    (
        "Persistence is off, so engine settings cannot be saved.",
        "Сохранение выключено, поэтому настройки движка нельзя сохранить.",
    ),
    (
        "Could not save the settings. Try again.",
        "Не удалось сохранить настройки. Повторите.",
    ),
    (
        "this host cannot restart the engine; restart seedpipe instead",
        "этот хост не может перезапустить движок; перезапустите seedpipe",
    ),
    (
        "this host manages the server's lifecycle; stop it there",
        "жизненным циклом сервера управляет этот хост; остановите его там",
    ),
    (
        "the server could not generate a pairing code",
        "сервер не смог создать код сопряжения",
    ),
    (
        "use a loopback connection or authenticated HTTPS for management",
        "для управления используйте локальное подключение или HTTPS с аутентификацией",
    ),
    (
        "access was denied; wait before asking again",
        "в доступе отказано; подождите, прежде чем просить снова",
    ),
    (
        "the last access request from this device still waits for an answer; wait a few seconds before asking again",
        "последний запрос доступа с этого устройства ещё ждёт ответа; подождите несколько секунд, прежде чем просить снова",
    ),
    (
        "too many apps are asking for access; answer them or wait a few minutes",
        "слишком много приложений просят доступ; ответьте им или подождите несколько минут",
    ),
    (
        "the server could not make an access request",
        "сервер не смог создать запрос доступа",
    ),
    (
        "this access request has expired or was already answered; ask again",
        "этот запрос доступа истёк или на него уже ответили; запросите снова",
    ),
    (
        "this request has expired or was already answered",
        "этот запрос истёк или на него уже ответили",
    ),
    (
        "send a small JSON object as the API reference describes",
        "отправьте небольшой JSON-объект, как описано в справочнике API",
    ),
    (
        "the pairing code is wrong, used or expired; issue a new one",
        "код сопряжения неверен, уже использован или истёк; создайте новый",
    ),
    (
        "wait a second before trying another code",
        "подождите секунду, прежде чем пробовать другой код",
    ),
    (
        "wait a second before trying another token",
        "подождите секунду, прежде чем пробовать другой токен",
    ),
    (
        "a valid Seedpipe credential is required",
        "нужны действительные учётные данные Seedpipe",
    ),
    (
        "without a token, torrents are added only through localhost or a loopback address; set a token to use another",
        "без токена торренты добавляются только через localhost или loopback-адрес; чтобы использовать другой, задайте токен",
    ),
    (
        "cross-site requests cannot change this server without a token",
        "запросы с других сайтов не могут менять этот сервер без токена",
    ),
    (
        "without a token, the API answers only to localhost or an IP address; set a token to use a host name",
        "без токена API отвечает только на localhost или IP-адрес; задайте токен, чтобы использовать имя хоста",
    ),
    (
        "without a token, playback answers only to IP addresses, localhost, local names and names allowed with --allow-host",
        "без токена воспроизведение отвечает только на IP-адреса, localhost, локальные имена и имена, разрешённые через --allow-host",
    ),
    (
        "too many .torrent fetches at once; try again",
        "слишком много одновременных загрузок .torrent; повторите",
    ),
    (
        "fetching .torrent files is shut down",
        "загрузка файлов .torrent остановлена",
    ),
    (
        "no HTTP client for .torrent links",
        "нет HTTP-клиента для ссылок на .torrent",
    ),
    (
        "this server cannot fetch .torrent links over its configured network path",
        "этот сервер не может загружать ссылки на .torrent через настроенный сетевой путь",
    ),
    (
        "the .torrent link did not answer in time",
        "ссылка на .torrent не ответила вовремя",
    ),
    (
        "the .torrent link could not be reached",
        "ссылка на .torrent недоступна",
    ),
    (
        "the .torrent link redirected nowhere",
        "ссылка на .torrent перенаправила в никуда",
    ),
    (
        "the .torrent link made too many redirects, or one off HTTP",
        "ссылка на .torrent сделала слишком много перенаправлений или ушла с HTTP",
    ),
    (
        "the .torrent link answered with an error status",
        "ссылка на .torrent ответила ошибкой",
    ),
    (
        "the .torrent link is larger than a .torrent file can be (16 MiB)",
        "ссылка на .torrent больше, чем может быть файл .torrent (16 MiB)",
    ),
    (
        "the .torrent download was cut short",
        "загрузка .torrent оборвалась",
    ),
    (
        "the .torrent link did not answer with a .torrent file",
        "ссылка на .torrent вернула не файл .torrent",
    ),
    (
        "the torrent failed; remove it and add it again",
        "торрент сломался; удалите его и добавьте снова",
    ),
    // Engine settings that fail validation (EngineSettings::validate).
    (
        "{} must be between {} and {}.",
        "{0t}: значение должно быть от {1} до {2t}.",
    ),
    ("Memory cache", "Кэш в памяти"),
    ("Cache burst", "Рост кэша"),
    ("Cache burst (0 for off)", "Рост кэша (0 — выключен)"),
    ("Peers per torrent", "Пиров на торрент"),
    ("Stall timeout", "Тайм-аут простоя"),
    (
        "Download limit (0 for none)",
        "Ограничение загрузки (0 — без ограничения)",
    ),
    (
        "Upload limit (0 for none)",
        "Ограничение отдачи (0 — без ограничения)",
    ),
    ("{n} seconds", "{0} {0:секунда|секунды|секунд}"),
    // Network access (network_access.rs), which the console shows too.
    (
        "Network access settings are open only to apps on this device.",
        "Настройки сетевого доступа открыты только приложениям на этом устройстве.",
    ),
    (
        "Network access settings are unavailable.",
        "Настройки сетевого доступа недоступны.",
    ),
    (
        "The certificate has expired. Import a new one.",
        "Срок действия сертификата истёк. Импортируйте новый.",
    ),
    (
        "The certificate is not valid yet. Check the date on this device.",
        "Сертификат ещё не действует. Проверьте дату на этом устройстве.",
    ),
    (
        "Could not read the saved network settings.",
        "Не удалось прочитать сохранённые настройки сети.",
    ),
    (
        "Could not apply the network settings.",
        "Не удалось применить настройки сети.",
    ),
    (
        "Could not save the network settings.",
        "Не удалось сохранить настройки сети.",
    ),
    (
        "Could not listen on HTTPS port {n} ({}).",
        "Не удалось открыть порт HTTPS {0} ({1}).",
    ),
    (
        "Enter an HTTPS port from 1 to 65535.",
        "Введите порт HTTPS от 1 до 65535.",
    ),
    (
        "Enter a hostname or IP address without a port.",
        "Введите имя хоста или IP-адрес без порта.",
    ),
    (
        "Enter at most {n} web origins.",
        "Введите не больше {0} веб-адресов.",
    ),
    (
        "Enter exact web origins for HTTPS. Wildcards are unavailable.",
        "Введите точные веб-адреса для HTTPS. Шаблоны не поддерживаются.",
    ),
    (
        "Import both the certificate chain and its private key.",
        "Импортируйте и цепочку сертификатов, и её закрытый ключ.",
    ),
    (
        "Each PEM file must be at most 64 KiB.",
        "Каждый файл PEM должен быть не больше 64 KiB.",
    ),
    (
        "Could not read the PEM certificate chain.",
        "Не удалось прочитать цепочку сертификатов PEM.",
    ),
    (
        "Import a PEM certificate chain to enable HTTPS.",
        "Чтобы включить HTTPS, импортируйте цепочку сертификатов PEM.",
    ),
    (
        "Enter a valid HTTPS hostname.",
        "Введите верное имя хоста HTTPS.",
    ),
    (
        "Could not read the leaf certificate.",
        "Не удалось прочитать сертификат сервера.",
    ),
    (
        "The certificate does not cover this hostname.",
        "Сертификат не подходит для этого имени хоста.",
    ),
    (
        "Enter the hostname if the certificate does not have a single non-wildcard DNS name.",
        "Введите имя хоста, если в сертификате нет ровно одного DNS-имени без подстановочных знаков.",
    ),
    (
        "Import an unencrypted PEM private key.",
        "Импортируйте незашифрованный закрытый ключ PEM.",
    ),
    (
        "The private key does not match the certificate or uses an unsupported algorithm.",
        "Закрытый ключ не подходит к сертификату или использует неподдерживаемый алгоритм.",
    ),
];

/// The web console.
#[cfg(feature = "web-ui")]
pub(super) const UI: &[(&str, &str)] = &[
    // Page titles (translated only whole) and the frame.
    ("Library · seedpipe", "Библиотека · seedpipe"),
    ("Settings · seedpipe", "Настройки · seedpipe"),
    ("Sign in · seedpipe", "Вход · seedpipe"),
    ("Skip to content", "Перейти к содержимому"),
    ("Main navigation", "Основная навигация"),
    ("Library", "Библиотека"),
    ("Settings", "Настройки"),
    ("API reference", "Справочник API"),
    ("Sign out", "Выйти"),
    ("Language", "Язык"),
    // Access requests.
    ("asks for access.", "просит доступ."),
    (
        "Allow it only if you asked for it and it shows the number",
        "Разрешайте, только если вы сами это начали и приложение показывает число",
    ),
    (
        "It can then manage torrents and settings.",
        "Приложение сможет управлять торрентами и настройками.",
    ),
    (
        "This also turns on Control from network: any device on this network that has the token can then manage seedpipe. The token travels unencrypted, so allow it only on a network you trust.",
        "Заодно включится управление из сети: любое устройство в этой сети, у которого есть токен, сможет управлять seedpipe. Токен передаётся без шифрования, поэтому разрешайте только в сети, которой доверяете.",
    ),
    ("Don't allow", "Не разрешать"),
    ("Allow", "Разрешить"),
    ("Access allowed.", "Доступ разрешён."),
    (
        "Access allowed. Control from network is on now.",
        "Доступ разрешён. Управление из сети теперь включено.",
    ),
    ("Access denied.", "В доступе отказано."),
    (
        "This request has expired or was already answered.",
        "Этот запрос истёк или на него уже ответили.",
    ),
    // Sign-in.
    ("Sign in to seedpipe", "Вход в seedpipe"),
    ("Management token", "Токен управления"),
    (
        "Shown on your TV under Phone, or set with",
        "Показан на телевизоре в разделе «Телефон» или задаётся параметром",
    ),
    ("on the daemon.", "при запуске демона."),
    ("Sign in", "Войти"),
    ("Or a pairing code", "Или код сопряжения"),
    (
        "Scan the QR code that",
        "Отсканируйте QR-код, который выводит",
    ),
    (
        "prints, or type its code. A code works once, for five minutes.",
        "или введите его код. Код действует один раз, пять минут.",
    ),
    ("Pair this device", "Подключить это устройство"),
    (
        "The management token was rejected.",
        "Токен управления отклонён.",
    ),
    (
        "The pairing code was rejected: it is wrong, used or expired. Run seedpipe pair for a new one.",
        "Код сопряжения отклонён: он неверен, уже использован или истёк. Выполните seedpipe pair, чтобы получить новый.",
    ),
    (
        "Too many sign-in attempts from this device. Wait a moment and try again.",
        "Слишком много попыток входа с этого устройства. Подождите немного и повторите.",
    ),
    // The library page.
    ("Now streaming", "Сейчас воспроизводится"),
    ("Paste link", "Вставить ссылку"),
    ("Add torrent", "Добавить торрент"),
    ("Adding torrent…", "Добавление торрента…"),
    (
        "Live updates stopped, so this page may be out of date.",
        "Обновления в реальном времени прекратились, страница может быть устаревшей.",
    ),
    ("Reload", "Обновить"),
    ("is out.", "вышел."),
    ("What's new", "Что нового"),
    (
        "Update it the way you installed it; on the TV, Settings &gt; About &gt; Check for updates installs it or names the file to install.",
        "Обновите его тем же способом, каким устанавливали; на телевизоре «Настройки &gt; О приложении &gt; Проверить обновления» установит его или назовёт файл для установки.",
    ),
    ("Dismiss", "Скрыть"),
    ("Drop a", "Перетащите файл"),
    ("file anywhere or", "в любое место или"),
    ("choose one", "выберите его"),
    (
        ", or paste a magnet link with",
        ", либо вставьте magnet-ссылку клавишами",
    ),
    ("Search torrents", "Поиск торрентов"),
    (
        "Title, torrent name or info hash",
        "Название, имя торрента или инфо-хеш",
    ),
    ("Sort", "Сортировка"),
    ("Apply", "Применить"),
    ("Filter by category", "Фильтр по категории"),
    ("All", "Все"),
    ("No category", "Без категории"),
    ("Movie", "Фильм"),
    ("Series", "Сериал"),
    ("Music", "Музыка"),
    ("Other", "Другое"),
    ("Newest first", "Сначала новые"),
    ("Name", "По названию"),
    ("Largest first", "Сначала большие"),
    ("Files", "Файлы"),
    ("Playlist link (.m3u)", "Ссылка на плейлист (.m3u)"),
    ("Copy magnet link", "Копировать magnet-ссылку"),
    ("Description page", "Страница описания"),
    ("Edit details", "Изменить сведения"),
    ("Debug report", "Отчёт для отладки"),
    ("Remove…", "Удалить…"),
    ("Close add torrent", "Закрыть добавление торрента"),
    ("Close", "Закрыть"),
    ("Close dialog", "Закрыть окно"),
    ("Loading…", "Загрузка…"),
    (
        "Could not load this. Check the connection, then close this and try again.",
        "Не удалось загрузить. Проверьте подключение, закройте окно и повторите.",
    ),
    (
        "The server refused that request (",
        "Сервер отклонил запрос (",
    ),
    (
        "). Reload the page and try again.",
        "). Обновите страницу и повторите.",
    ),
    (
        "Could not reach Seedpipe. Check the connection and try again.",
        "Не удалось связаться с Seedpipe. Проверьте подключение и повторите.",
    ),
    ("No torrents yet", "Торрентов пока нет"),
    (
        "Add a magnet link, info hash or .torrent file to get started.",
        "Добавьте magnet-ссылку, инфо-хеш или файл .torrent, чтобы начать.",
    ),
    (
        "No torrents match your filters.",
        "Нет торрентов, подходящих под фильтры.",
    ),
    ("Clear filters", "Сбросить фильтры"),
    ("{n} torrents", "{0} {0:торрент|торрента|торрентов}"),
    ("{n} torrent", "{0} {0:торрент|торрента|торрентов}"),
    ("{n} seeders", "{0} {0:сид|сида|сидов}"),
    ("{n} seeder", "{0} {0:сид|сида|сидов}"),
    ("{n} peers", "{0} {0:пир|пира|пиров}"),
    ("New", "Новое"),
    ("Continue watching", "Продолжить просмотр"),
    (", play from the start", ", воспроизвести с начала"),
    (
        "Removed from Continue watching.",
        "Убрано из «Продолжить просмотр».",
    ),
    // Card states.
    ("Playing", "Воспроизводится"),
    (
        "A player is streaming from this torrent.",
        "Плеер получает поток из этого торрента.",
    ),
    ("Buffering", "Буферизация"),
    (
        "Getting the start of a file ready to play.",
        "Начало файла готовится к воспроизведению.",
    ),
    ("Slow", "Медленно"),
    (
        "The download is slower than the video needs.",
        "Загрузка медленнее, чем нужно видео.",
    ),
    ("Idle", "Простаивает"),
    (
        "Resting to save resources. It wakes when you press play.",
        "Отдыхает, экономя ресурсы. Проснётся, когда вы начнёте просмотр.",
    ),
    ("Looking for peers", "Поиск пиров"),
    (
        "Loaded, but no peers are connected yet, so nothing can download.",
        "Загружен, но пиров пока нет, поэтому загружать нечего.",
    ),
    ("Ready to play", "Готов к просмотру"),
    (
        "Loaded and connected to the swarm.",
        "Загружен и подключён к рою.",
    ),
    ("Not started", "Не запущен"),
    (
        "Temporary · removed when idle",
        "Временный · удалится при простое",
    ),
    (
        "Not saved in the library and saves no positions: removed 5 minutes after nothing plays from it. Keep saves it.",
        "Не сохранён в библиотеке и не запоминает позиции: удалится через 5 минут после окончания просмотра. «Оставить» сохранит его.",
    ),
    ("Keep", "Оставить"),
    ("Kept in the library.", "Оставлен в библиотеке."),
    ("Could not keep the torrent", "Не удалось оставить торрент"),
    (
        "Saved in the library. It starts when you press play.",
        "Сохранён в библиотеке. Запустится, когда вы начнёте просмотр.",
    ),
    // Card and file controls.
    (
        "Resume or start over {}",
        "Продолжить или начать заново: {0}",
    ),
    (
        "Choose a file to play from {}",
        "Выбрать файл для просмотра: {0}",
    ),
    ("Copy stream link for {}", "Копировать ссылку на поток: {0}"),
    (
        "Copy playlist link for {}",
        "Копировать ссылку на плейлист: {0}",
    ),
    ("Copy stream link", "Копировать ссылку на поток"),
    ("Copy playlist link", "Копировать ссылку на плейлист"),
    ("More actions for {}", "Другие действия: {0}"),
    ("Watch in browser: {}", "Смотреть в браузере: {0}"),
    ("Watch in browser", "Смотреть в браузере"),
    ("Start over {}", "Сначала: {0}"),
    ("Start over", "Сначала"),
    ("Resume {n}, {}", "Продолжить с {0}: {1}"),
    ("Resume {n}", "Продолжить с {0}"),
    ("Play all", "Смотреть все"),
    ("Play {}", "Смотреть {0}"),
    ("Play", "Смотреть"),
    ("Forget where it stopped", "Забыть позицию просмотра"),
    ("Forget where {} stopped", "Забыть позицию просмотра: {0}"),
    ("Watched", "Просмотрено"),
    ("Stopped at {n} of {n}", "Остановлено на {0} из {1}"),
    ("Stopped at {n}", "Остановлено на {0}"),
    ("Watched to about {n}%", "Просмотрено примерно на {0}%"),
    ("Other files", "Другие файлы"),
    ("Subtitles:", "Субтитры:"),
    ("Stream link: {}", "Ссылка на поток: {0}"),
    ("Stream link", "Ссылка на поток"),
    // The torrent's page and the player.
    ("Peers", "Пиры"),
    (
        "{n} connected, {n} seeding, {n} known",
        "подключено: {0}, раздают: {1}, известно: {2}",
    ),
    ("Playlist (.m3u)", "Плейлист (.m3u)"),
    ("Size", "Размер"),
    ("{b} in {n} files", "{0}, {1} {1:файл|файла|файлов}"),
    ("{b} in {n} file", "{0}, {1} {1:файл|файла|файлов}"),
    ("Added", "Добавлен"),
    ("Info hash", "Инфо-хеш"),
    ("Magnet link", "Magnet-ссылка"),
    ("Back to the library", "Назад в библиотеку"),
    ("No debug report", "Нет отчёта для отладки"),
    ("Not in the library", "Нет в библиотеке"),
    (
        "This torrent is not in the library. It may have been removed.",
        "Этого торрента нет в библиотеке. Возможно, он удалён.",
    ),
    (
        "This torrent is not in the library.",
        "Этого торрента нет в библиотеке.",
    ),
    ("Cannot play this here", "Здесь это не воспроизвести"),
    (
        "Browsers play MP4, WebM and Ogg video and common audio files. Open the torrent's page for a stream link to use in an app.",
        "Браузеры воспроизводят видео MP4, WebM и Ogg и распространённые аудиофайлы. Откройте страницу торрента, чтобы взять ссылку на поток для приложения.",
    ),
    (
        "This torrent is not loaded right now, so there is no report. Play something from it, then try again.",
        "Этот торрент сейчас не загружен, поэтому отчёта нет. Запустите из него что-нибудь и повторите.",
    ),
    (
        "The torrent is busy. Go back and try again in a moment.",
        "Торрент занят. Вернитесь и повторите через минуту.",
    ),
    ("Resumes at", "Продолжится с"),
    (
        ". If your player starts at the beginning, jump to {}.",
        ". Если плеер начнёт сначала, перемотайте на {0}.",
    ),
    (
        "This browser cannot play it here.",
        "Этот браузер не может воспроизвести это здесь.",
    ),
    ("Open the stream", "Открыть поток"),
    (
        "Not playing, or no sound? Some codecs play only in an app such as VLC: give it the",
        "Не воспроизводится или нет звука? Некоторые кодеки работают только в приложениях вроде VLC: откройте в нём",
    ),
    ("stream link", "ссылку на поток"),
    // Dialogs.
    ("Edit torrent details", "Изменить сведения о торренте"),
    ("Category", "Категория"),
    ("Title", "Название"),
    ("Original title", "Оригинальное название"),
    ("Optional", "Необязательно"),
    ("Poster URL", "URL постера"),
    ("Poster preview", "Предпросмотр постера"),
    ("Description URL", "URL описания"),
    ("Save details", "Сохранить сведения"),
    ("Saving…", "Сохранение…"),
    ("Cancel", "Отмена"),
    ("Remove", "Удалить"),
    (
        "? Any open streams for this torrent will stop.",
        "? Все открытые потоки этого торрента остановятся.",
    ),
    ("Remove torrent", "Удалить торрент"),
    ("Remove all", "Удалить все"),
    (
        "Remove {n} torrents?",
        "Удалить {0} {0:торрент|торрента|торрентов}?",
    ),
    (
        "Remove {n} torrent?",
        "Удалить {0} {0:торрент|торрента|торрентов}?",
    ),
    (
        "Any open streams for these torrents will stop.",
        "Все открытые потоки этих торрентов остановятся.",
    ),
    ("no trackers", "нет трекеров"),
    ("{n} trackers", "{0} {0:трекер|трекера|трекеров}"),
    ("1 tracker", "1 трекер"),
    (
        "This browser could not copy automatically. The link is selected: press",
        "Этот браузер не смог скопировать автоматически. Ссылка выделена: нажмите",
    ),
    (
        ", or long-press it on a phone.",
        "или нажмите и удерживайте её на телефоне.",
    ),
    ("Copy again", "Скопировать снова"),
    ("Magnet link copied.", "Magnet-ссылка скопирована."),
    (
        "Selected. Copy it with your keyboard.",
        "Выделено. Скопируйте с клавиатуры.",
    ),
    ("Stream URL for your player", "Адрес потока для плеера"),
    ("Playlist URL for your player", "Адрес плейлиста для плеера"),
    ("M3U playlist", "Плейлист M3U"),
    (
        "This link works on this device. For another device, set a reachable playback address in",
        "Эта ссылка работает на этом устройстве. Для другого устройства укажите доступный адрес воспроизведения в разделе",
    ),
    (
        "Expires in {n} hours.",
        "Истекает через {0} {0:час|часа|часов}.",
    ),
    (
        "Expires in {n} hour.",
        "Истекает через {0} {0:час|часа|часов}.",
    ),
    (
        "Expires in {n} minutes.",
        "Истекает через {0} {0:минуту|минуты|минут}.",
    ),
    (
        "Expires in {n} minute.",
        "Истекает через {0} {0:минуту|минуты|минут}.",
    ),
    (
        "Expires in {n} seconds.",
        "Истекает через {0} {0:секунду|секунды|секунд}.",
    ),
    (
        "Expires in {n} second.",
        "Истекает через {0} {0:секунду|секунды|секунд}.",
    ),
    ("Back to files", "Назад к файлам"),
    ("Share…", "Поделиться…"),
    ("Audio track", "Звуковая дорожка"),
    ("Fullscreen", "Полноэкранный режим"),
    ("Next file", "Следующий файл"),
    ("Next:", "Далее:"),
    ("Media player", "Медиаплеер"),
    ("Movie position", "Позиция в фильме"),
    ("Mute", "Выключить звук"),
    (
        "Open the original stream in an app",
        "Открыть исходный поток в приложении",
    ),
    ("PiP", "Картинка в картинке"),
    ("Picture-in-picture", "Картинка в картинке"),
    ("Playback speed", "Скорость воспроизведения"),
    ("Torrent statistics", "Статистика торрента"),
    ("Media info", "Сведения о файле"),
    ("Download speed", "Скорость загрузки"),
    ("Upload speed", "Скорость отдачи"),
    ("Connected seeders", "Подключённые сиды"),
    ("Connected peers", "Подключённые пиры"),
    ("File size", "Размер файла"),
    ("Torrent size", "Размер торрента"),
    ("Downloaded this session", "Загружено за сеанс"),
    ("Pieces in memory", "Части в памяти"),
    ("File format", "Формат файла"),
    ("Duration", "Длительность"),
    ("Resolution", "Разрешение"),
    ("Subtitles off", "Без субтитров"),
    ("Subtitles", "Субтитры"),
    ("Volume", "Громкость"),
    ("Open in VLC", "Открыть в VLC"),
    ("Copy link", "Копировать ссылку"),
    ("Link copied.", "Ссылка скопирована."),
    ("Copied ✓", "Скопировано ✓"),
    (
        "Paste it into your media player’s network stream field.",
        "Вставьте её в поле сетевого потока вашего медиаплеера.",
    ),
    // Buffering and stream statistics.
    ("Starting to buffer…", "Начинается буферизация…"),
    ("Buffering ended.", "Буферизация завершена."),
    (
        "Buffered {b} · ready to play.",
        "Буферизовано {0} · можно смотреть.",
    ),
    (
        "Buffering {n}% · {b} of {b}",
        "Буферизация {0}% · {1} из {2}",
    ),
    ("Buffering {n}%", "Буферизация {0}%"),
    ("{b} of {b}", "{0} из {1}"),
    ("about {n} s left", "осталось около {0} с"),
    ("Auto: {n} s", "Авто: {0} с"),
    ("Auto: measuring", "Авто: измерение"),
    (
        "Memory holds {n} s of the {n} s asked. A larger Memory cache in Settings holds more.",
        "В памяти помещается {0} с из запрошенных {1} с. Больше вместит увеличенный кэш в памяти в настройках.",
    ),
    ("Open Settings", "Открыть настройки"),
    (
        "Wait for buffering to finish for smooth start.",
        "Дождитесь окончания буферизации для плавного старта.",
    ),
    ("Buffering progress", "Ход буферизации"),
    ("Still loading the torrent…", "Торрент ещё загружается…"),
    ("Download {b}/s", "Загрузка {0}/s"),
    ("needs {b}/s", "нужно {0}/s"),
    ("media rate not known yet", "битрейт пока неизвестен"),
    ("↓ {b}/s torrent download", "↓ {0}/s загрузка торрента"),
    (
        "server buffer {} / {} target",
        "буфер сервера {0} / цель {1}",
    ),
    ("server buffer {}", "буфер сервера {0}"),
    ("{b} served", "отдано {0}"),
    (
        "Server buffer {n} percent of target",
        "Буфер сервера: {0}% от цели",
    ),
    ("Slow connection", "Медленное соединение"),
    ("Marginal speed", "Скорость на пределе"),
    ("Speed OK", "Скорость в норме"),
    (
        "Connection too slow for smooth playback",
        "Скорости соединения не хватает для плавного воспроизведения",
    ),
    (
        "No peers found yet, so nothing is downloading. Check the DHT and port settings.",
        "Пиры пока не найдены, поэтому ничего не загружается. Проверьте настройки DHT и порта.",
    ),
    (
        "No peers yet, so nothing downloads.",
        "Пиров пока нет, поэтому ничего не загружается.",
    ),
    ("Check settings", "Проверить настройки"),
    ("File {n}", "Файл {0}"),
    ("Reader paused", "Чтение приостановлено"),
    ("Stalled", "Нет данных"),
    ("Waiting", "Ожидание"),
    ("Serving", "Отдача"),
    ("Playback link for {}", "Ссылка для воспроизведения: {0}"),
    ("Playback link", "Ссылка для воспроизведения"),
    (
        "Show the playback link",
        "Показать ссылку для воспроизведения",
    ),
    (
        "Stream statistics temporarily unavailable.",
        "Статистика потока временно недоступна.",
    ),
    ("Stop buffering {}", "Остановить буферизацию: {0}"),
    ("Stop buffering", "Остановить буферизацию"),
    ("Stop", "Стоп"),
    ("Copy link for {}", "Копировать ссылку: {0}"),
    // Adding.
    (
        "Magnet link, info hash or .torrent link",
        "Magnet-ссылка, инфо-хеш или ссылка на .torrent",
    ),
    ("or", "или"),
    ("Upload a .torrent file", "Загрузить файл .torrent"),
    (
        "Title and artwork (optional)",
        "Название и обложка (необязательно)",
    ),
    (
        "Defaults to the torrent name",
        "По умолчанию — имя торрента",
    ),
    (
        "Could not get its details from peers. Add it again later, or upload the .torrent file.",
        "Не удалось получить сведения от пиров. Добавьте его позже или загрузите файл .torrent.",
    ),
    (
        "Fetching details from peers…",
        "Получение сведений от пиров…",
    ),
    (
        "Could not read the upload form.",
        "Не удалось прочитать форму загрузки.",
    ),
    ("Torrent added.", "Торрент добавлен."),
    (
        "Torrent already registered.",
        "Этот торрент уже в библиотеке.",
    ),
    (
        "Still fetching the torrent's details from peers. It appears in the library when they arrive.",
        "Сведения о торренте ещё получаются от пиров. Он появится в библиотеке, когда они придут.",
    ),
    (
        "This file is not a valid .torrent file.",
        "Это не корректный файл .torrent.",
    ),
    (
        "Enter a magnet link, a 40-character info hash or a link to a .torrent file, or choose a .torrent file (not both).",
        "Введите magnet-ссылку, 40-символьный инфо-хеш или ссылку на файл .torrent либо выберите файл .torrent (не то и другое сразу).",
    ),
    (
        "Could not download a .torrent file from that link. Check it opens, or download it and choose the file.",
        "Не удалось скачать файл .torrent по этой ссылке. Проверьте, что она открывается, или скачайте его и выберите файл.",
    ),
    (
        "Choose a category from the list.",
        "Выберите категорию из списка.",
    ),
    (
        "Could not read the upload. A .torrent file can be at most 16 MiB.",
        "Не удалось прочитать загрузку. Файл .torrent может быть не больше 16 MiB.",
    ),
    (
        "The server is busy. Try again in a moment.",
        "Сервер занят. Повторите через минуту.",
    ),
    (
        "No peer sent the torrent's details in time. Try again later, or upload the .torrent file.",
        "Ни один пир не прислал сведения о торренте вовремя. Повторите позже или загрузите файл .torrent.",
    ),
    (
        "Could not get the torrent's details from peers. Try again later, or upload the .torrent file.",
        "Не удалось получить сведения о торренте от пиров. Повторите позже или загрузите файл .torrent.",
    ),
    (
        "This torrent's pieces are too large for the server's memory limit. Raise the cache size in Settings.",
        "Части этого торрента слишком велики для лимита памяти сервера. Увеличьте размер кэша в настройках.",
    ),
    (
        "Could not forget where it stopped. Try again.",
        "Не удалось забыть позицию просмотра. Повторите.",
    ),
    (
        "Could not read the edit form.",
        "Не удалось прочитать форму изменения.",
    ),
    ("Torrent details saved.", "Сведения о торренте сохранены."),
    ("Torrent removed.", "Торрент удалён."),
    ("Torrents removed.", "Торренты удалены."),
    ("This file is empty.", "Этот файл пуст."),
    (
        "This file is no longer in the torrent.",
        "Этого файла больше нет в торренте.",
    ),
    ("This torrent was removed.", "Этот торрент удалён."),
    (
        "Buffering could not start. The link still plays.",
        "Буферизация не запустилась. Ссылка всё равно воспроизводится.",
    ),
    // Settings.
    ("Settings sections", "Разделы настроек"),
    ("Playback", "Воспроизведение"),
    ("Network &amp; cache", "Сеть и кэш"),
    ("Security &amp; access", "Безопасность и доступ"),
    ("About", "О программе"),
    ("Version", "Версия"),
    ("Commit", "Коммит"),
    ("Commit date", "Дата коммита"),
    ("Recent stops", "Последние остановки"),
    ("Recent warnings", "Последние предупреждения"),
    ("Previous run", "Предыдущий запуск"),
    ("not recorded", "нет данных"),
    ("License", "Лицензия"),
    ("Privacy", "Конфиденциальность"),
    (
        "The developers collect no personal data.",
        "Разработчики не собирают персональные данные.",
    ),
    ("Donate", "Поддержать проект"),
    (
        "seedpipe is free. Donations pay for development time and test devices.",
        "seedpipe бесплатен. Пожертвования идут на время разработки и тестовые устройства.",
    ),
    ("Ways to donate", "Способы поддержать"),
    ("Updates", "Обновления"),
    ("is available.", "доступен."),
    ("Up to date.", "Установлена последняя версия."),
    ("Not checked yet.", "Ещё не проверялось."),
    (
        "Off. Turn it on in",
        "Проверка выключена. Включите её в разделе",
    ),
    ("Off.", "Проверка выключена."),
    (
        "cannot send HTTP over the configured network path: {}",
        "нельзя отправить HTTP-запрос по заданному сетевому пути: {0}",
    ),
    ("Checked just now.", "Проверено только что."),
    (
        "Checked {n} minute ago.",
        "Проверено {0} {0:минуту|минуты|минут} назад.",
    ),
    (
        "Checked {n} minutes ago.",
        "Проверено {0} {0:минуту|минуты|минут} назад.",
    ),
    (
        "Checked {n} hour ago.",
        "Проверено {0} {0:час|часа|часов} назад.",
    ),
    (
        "Checked {n} hours ago.",
        "Проверено {0} {0:час|часа|часов} назад.",
    ),
    (
        "Checked {n} day ago.",
        "Проверено {0} {0:день|дня|дней} назад.",
    ),
    (
        "Checked {n} days ago.",
        "Проверено {0} {0:день|дня|дней} назад.",
    ),
    (
        "The last check failed: {}",
        "Последняя проверка не удалась: {0t}",
    ),
    // Why an update check failed (update.rs).
    ("GitHub did not answer in time", "GitHub не ответил вовремя"),
    (
        "GitHub could not be reached",
        "Не удалось связаться с GitHub",
    ),
    ("GitHub answered {n}", "GitHub ответил {0}"),
    (
        "GitHub's answer is too large",
        "Ответ GitHub слишком большой",
    ),
    ("GitHub's answer was cut off", "Ответ GitHub оборвался"),
    (
        "GitHub's answer names no release",
        "В ответе GitHub нет выпуска",
    ),
    ("Live", "Сразу"),
    ("applies right away", "применяется сразу"),
    ("Restart", "Перезапуск"),
    ("set when the daemon starts", "задаётся при запуске демона"),
    ("Set at launch", "Задано при запуске"),
    ("fixed by a launch option", "закреплено параметром запуска"),
    (
        "Engine settings that apply when it starts.",
        "Настройки движка, которые применяются при его запуске.",
    ),
    ("Playback address", "Адрес воспроизведения"),
    (
        "The HTTP(S) address your player can reach. Leave blank to use the default.",
        "HTTP(S)-адрес, доступный вашему плееру. Оставьте пустым, чтобы использовать значение по умолчанию.",
    ),
    ("Signed-link lifetime", "Срок действия подписанной ссылки"),
    ("minutes", "минут"),
    ("{n} minutes", "{0} {0:минута|минуты|минут}"),
    (
        "Up to {n} minutes. Applies when token authentication is enabled.",
        "До {0} минут. Действует, когда включена аутентификация по токену.",
    ),
    ("Buffer before play", "Буфер перед воспроизведением"),
    (
        "How much video to load before the player opens. Auto waits just long enough for your connection: a few seconds when it is fast, longer when it is slow. Off starts at once but may pause early.",
        "Сколько видео загрузить до открытия плеера. «Авто» ждёт ровно столько, сколько нужно вашему соединению: несколько секунд на быстром, дольше на медленном. «Выкл.» запускает сразу, но возможны паузы в начале.",
    ),
    ("Auto", "Авто"),
    ("{n} s", "{0} с"),
    (
        "Save playback settings",
        "Сохранить настройки воспроизведения",
    ),
    (
        "Changes apply to newly generated console links and are saved across restarts.",
        "Изменения действуют для новых ссылок консоли и сохраняются после перезапуска.",
    ),
    (
        "Changes apply to newly generated console links and reset when the daemon restarts.",
        "Изменения действуют для новых ссылок консоли и сбрасываются при перезапуске демона.",
    ),
    (
        "Link lifetime must be between 1 and {n} minutes.",
        "Срок действия ссылки должен быть от 1 до {0} минут.",
    ),
    (
        "Buffer before play must be Auto or between 0 and {n} seconds.",
        "Буфер перед воспроизведением должен быть «Авто» или от 0 до {0} секунд.",
    ),
    (
        "Enter an HTTP(S) origin with no path, query, credentials or fragment.",
        "Введите HTTP(S)-адрес без пути, параметров, учётных данных и фрагмента.",
    ),
    (
        "Playback settings saved.",
        "Настройки воспроизведения сохранены.",
    ),
    (
        "Could not read the settings form.",
        "Не удалось прочитать форму настроек.",
    ),
    ("Network access", "Сетевой доступ"),
    (
        "Server URL for web apps:",
        "Адрес сервера для веб-приложений:",
    ),
    ("Open HTTPS settings", "Открыть настройки по HTTPS"),
    ("HTTPS is off.", "HTTPS выключен."),
    (
        "HTTPS is off. Open the console again from the TV’s Phone screen.",
        "HTTPS выключен. Откройте консоль снова с экрана «Телефон» на телевизоре.",
    ),
    (
        "Certificate expires {} (UTC).",
        "Сертификат действует до {0} (UTC).",
    ),
    (
        "This page came over plain HTTP, so it does not take a private key. Use Network access in the TV app’s Settings, or open the HTTPS settings once HTTPS is on.",
        "Эта страница открыта по обычному HTTP и не принимает закрытый ключ. Используйте «Сетевой доступ» в настройках приложения на телевизоре или, когда HTTPS включён, откройте настройки по HTTPS.",
    ),
    ("Enable HTTPS", "Включить HTTPS"),
    ("Certificate hostname", "Имя хоста в сертификате"),
    ("HTTPS port", "Порт HTTPS"),
    ("Certificate chain (PEM)", "Цепочка сертификатов (PEM)"),
    ("Private key (PEM)", "Закрытый ключ (PEM)"),
    (
        "Import both PEM files to install or replace the certificate. Leave both blank to keep the current certificate.",
        "Чтобы установить или заменить сертификат, импортируйте оба файла PEM. Оставьте оба поля пустыми, чтобы сохранить текущий.",
    ),
    (
        "Allowed web origins, one per line",
        "Разрешённые веб-адреса, по одному в строке",
    ),
    ("Save network settings", "Сохранить настройки сети"),
    ("Network settings saved.", "Настройки сети сохранены."),
    (
        "Use PEM files encoded as text.",
        "Используйте файлы PEM в текстовом виде.",
    ),
    ("Management token is", "Токен управления"),
    ("on", "включён"),
    ("off", "выключен"),
    (
        ". Sign-in is required and playback links are signed and expire.",
        ". Нужен вход, а ссылки для воспроизведения подписываются и истекают.",
    ),
    (
        ". Anyone who can reach this console can manage it; links do not expire. Start the daemon with",
        ". Любой, кто может открыть эту консоль, может ею управлять; ссылки не истекают. Запустите демон с параметром",
    ),
    ("to require sign-in.", "чтобы требовать вход."),
    (
        "Sign-ins survive restarts until the token changes.",
        "Входы сохраняются после перезапуска, пока не сменится токен.",
    ),
    (
        "Sign-ins end when the daemon restarts.",
        "Входы завершаются при перезапуске демона.",
    ),
    (
        "Open to devices on your local network (IP addresses only), with sign-in. {}",
        "Открыта для устройств вашей локальной сети (только по IP-адресам), со входом. {0t}",
    ),
    (
        "This computer only (loopback), with sign-in. {}",
        "Только этот компьютер (loopback), со входом. {0t}",
    ),
    (
        "This computer only (loopback).",
        "Только этот компьютер (loopback).",
    ),
    (
        "Yes. Torrents, resume positions and these settings survive restarts.",
        "Да. Торренты, позиции просмотра и эти настройки сохраняются после перезапуска.",
    ),
    (
        "No. Persistence is off, so the library and these settings reset when the daemon restarts.",
        "Нет. Сохранение выключено, поэтому библиотека и эти настройки сбрасываются при перезапуске демона.",
    ),
    ("Web console", "Веб-консоль"),
    ("Saves library", "Хранит библиотеку"),
    // Engine settings.
    ("Profile:", "Профиль:"),
    (
        ". Leave a number blank to use the default.",
        ". Оставьте число пустым, чтобы использовать значение по умолчанию.",
    ),
    ("Saved · restart to apply", "Сохранено · нужен перезапуск"),
    ("{} Set by", "{0t} Задано параметром"),
    ("Set by", "Задано параметром"),
    (
        "at launch, so it cannot be changed here.",
        "при запуске, поэтому здесь не меняется.",
    ),
    ("Applies at once", "Применяется сразу"),
    ("Default: {}", "По умолчанию: {0t}"),
    ("Running: {}", "Сейчас: {0t}"),
    ("Default", "По умолчанию"),
    ("On", "Вкл"),
    ("Off", "Выкл."),
    ("Memory cache for video data", "Кэш видеоданных в памяти"),
    ("{n} MiB (auto)", "{0} MiB (авто)"),
    (
        "Cache burst while downloading flat out",
        "Рост кэша при загрузке на полной скорости",
    ),
    (
        "While a stream downloads as fast as peers send, the cache may grow to this in total, then shrinks back about 10 seconds after. Only as far as free memory allows. 0 turns it off.",
        "Пока поток загружается так быстро, как отдают пиры, кэш может вырасти до этого размера, а примерно через 10 секунд после — уменьшается обратно. Лишь насколько позволяет свободная память. 0 выключает.",
    ),
    (
        "How far ahead seedpipe can buffer. More smooths out slow peers but uses more RAM.",
        "Насколько вперёд seedpipe может буферизовать. Больше — сглаживает медленных пиров, но расходует больше памяти.",
    ),
    ("peers", "пиров"),
    (
        "Connected peers to aim for.",
        "Сколько подключённых пиров поддерживать.",
    ),
    ("BitTorrent port", "Порт BitTorrent"),
    ("a free port", "свободный порт"),
    (
        "Port peers connect to. 0 or blank picks a free port and keeps it across restarts while it stays free.",
        "Порт для входящих подключений пиров. 0 или пусто — выбрать свободный порт и сохранять его между перезапусками, пока он свободен.",
    ),
    (
        "Port peers connect to. 0 or blank picks a free port at every start.",
        "Порт для входящих подключений пиров. 0 или пусто — выбирать свободный порт при каждом запуске.",
    ),
    ("not listening", "не слушает"),
    ("seconds", "секунд"),
    (
        "A stream fails after waiting this long for data.",
        "Поток завершается ошибкой, если данных нет столько времени.",
    ),
    ("none", "нет"),
    ("Download limit", "Ограничение загрузки"),
    ("Upload limit", "Ограничение отдачи"),
    (
        "{} 0 for none, else at least {n} KiB/s.",
        "{0t} 0 — без ограничения, иначе не меньше {1} KiB/s.",
    ),
    (
        "Most seedpipe downloads per second, over all torrents. Blocks a stream needs right away are let through first.",
        "Сколько seedpipe загружает в секунду, по всем торрентам. Блоки, нужные потоку немедленно, пропускаются первыми.",
    ),
    (
        "Most seedpipe uploads per second, over all torrents.",
        "Сколько seedpipe отдаёт в секунду, по всем торрентам.",
    ),
    ("DHT peer discovery", "Поиск пиров через DHT"),
    (
        "Find peers without trackers.",
        "Находить пиров без трекеров.",
    ),
    ("Public trackers", "Публичные трекеры"),
    (
        "Also ask a built-in list of public trackers for peers. Not while DHT is off, nor for private torrents once their file list is known.",
        "Искать пиров и через встроенный список публичных трекеров. Не работает при выключенном DHT и для приватных торрентов, когда известен их список файлов.",
    ),
    ("UPnP port mapping", "Проброс порта через UPnP"),
    (
        "Ask the router to forward the BitTorrent port so more peers can connect to you.",
        "Просить роутер пробросить порт BitTorrent, чтобы к вам могло подключиться больше пиров.",
    ),
    (
        "NAT-PMP and PCP port mapping",
        "Проброс порта через NAT-PMP и PCP",
    ),
    (
        "Ask the router to forward the BitTorrent port over NAT-PMP or PCP: one small message per hour.",
        "Просить роутер пробросить порт BitTorrent по NAT-PMP или PCP: одно короткое сообщение в час.",
    ),
    ("Check for updates", "Проверять обновления"),
    (
        "Ask GitHub once a day whether a newer seedpipe is out, and say so here and on the TV. Nothing is downloaded or installed.",
        "Раз в день спрашивать GitHub, не вышел ли новый seedpipe, и сообщать об этом здесь и на TV. Ничего не скачивается и не устанавливается.",
    ),
    (
        "Persistence is off, so these settings cannot be saved. Use launch options instead.",
        "Сохранение выключено, поэтому эти настройки нельзя сохранить. Используйте параметры запуска.",
    ),
    (
        "Saved on this device. They apply when the engine restarts; restarting stops playback for a few seconds.",
        "Сохраняются на этом устройстве. Применяются при перезапуске движка; перезапуск прерывает воспроизведение на несколько секунд.",
    ),
    (
        "Saved with the library. Launch options win over saved values. Restart seedpipe to apply.",
        "Сохраняются вместе с библиотекой. Параметры запуска важнее сохранённых значений. Перезапустите seedpipe, чтобы применить.",
    ),
    ("The port was set by", "Порт задан параметром"),
    (
        "at launch: change it there, or use 0 for a free one, and restart seedpipe.",
        "при запуске: измените его там или укажите 0 для свободного порта и перезапустите seedpipe.",
    ),
    (
        "Choose another port, or 0 for a free one, and restart.",
        "Выберите другой порт или 0 для свободного и перезапустите.",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0) and the DHT. {}",
        "Пиры не принимаются: не удалось занять порт BitTorrent {0} ({1}), как и любой другой. Другие пиры не могут подключиться к seedpipe. Он по-прежнему подключается сам по TCP и спрашивает пиров у трекеров (объявляя порт 0) и в DHT. {2t}",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0). {}",
        "Пиры не принимаются: не удалось занять порт BitTorrent {0} ({1}), как и любой другой. Другие пиры не могут подключиться к seedpipe. Он по-прежнему подключается сам по TCP и спрашивает пиров у трекеров (объявляя порт 0). {2t}",
    ),
    (
        "BitTorrent port {} could not be bound ({}), so seedpipe listens on port {} until it restarts. Peers can still connect in, but a router forward or firewall rule for port {} does not reach it. {}",
        "Не удалось занять порт BitTorrent {0} ({1}), поэтому seedpipe слушает порт {2} до перезапуска. Пиры по-прежнему могут подключаться, но проброс на роутере или правило файрвола для порта {3} до него не доходят. {4t}",
    ),
    ("Save for next start", "Сохранить до следующего запуска"),
    ("Save and restart", "Сохранить и перезапустить"),
    (
        "Saved. Restarting the engine; this page reloads in a few seconds.",
        "Сохранено. Движок перезапускается; страница обновится через несколько секунд.",
    ),
    (
        "Saved. A restart is already under way; restart again in a few seconds to apply this change.",
        "Сохранено. Перезапуск уже идёт; перезапустите ещё раз через несколько секунд, чтобы применить это изменение.",
    ),
    (
        "Saved. Restart the engine to apply.",
        "Сохранено. Перезапустите движок, чтобы применить.",
    ),
    (
        "Saved. Restart seedpipe to apply.",
        "Сохранено. Перезапустите seedpipe, чтобы применить.",
    ),
    ("{} must be a whole number.", "{0t}: нужно целое число."),
    (
        "BitTorrent port (0 to 65535)",
        "Порт BitTorrent (от 0 до 65535)",
    ),
];
