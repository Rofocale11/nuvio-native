//! English → French. Keys are the English as it reaches the viewer (HTML
//! entities kept, whitespace single); `{}` captures text, put back as `{0}`,
//! `{1}`, … or as a plural form, `{0:singular|plural}`. Patterns are tried in
//! order, so a narrower one comes before a wider one. Units (MiB, KiB/s) stay
//! as they are.

/// API problems: their HTTP status titles and details.
pub(super) const API: &[(&str, &str)] = &[
    ("Bad Request", "Requête incorrecte"),
    ("Unauthorized", "Authentification requise"),
    ("Forbidden", "Accès interdit"),
    ("Not Found", "Introuvable"),
    ("Method Not Allowed", "Méthode non autorisée"),
    ("Conflict", "Conflit"),
    ("Payload Too Large", "Contenu trop volumineux"),
    ("Unsupported Media Type", "Type de média non pris en charge"),
    ("Range Not Satisfiable", "Plage demandée non disponible"),
    ("Unprocessable Entity", "Contenu impossible à traiter"),
    ("Too Many Requests", "Trop de requêtes"),
    ("Internal Server Error", "Erreur interne du serveur"),
    ("Not Implemented", "Fonction non implémentée"),
    ("Bad Gateway", "Erreur de passerelle"),
    ("Service Unavailable", "Service indisponible"),
    (
        "Gateway Timeout",
        "Délai de réponse de la passerelle dépassé",
    ),
    ("Request failed", "Échec de la requête"),
    ("torrent not found", "torrent introuvable"),
    ("file not found", "fichier introuvable"),
    ("the torrent is not loaded", "le torrent n’est pas chargé"),
    (
        "the torrent is asleep or closing",
        "le torrent est en veille ou en cours de fermeture",
    ),
    (
        "the torrent is busy; retry shortly",
        "le torrent est occupé. Réessayez dans un instant",
    ),
    (
        "the torrent is loading or busy; retry",
        "le torrent est en cours de chargement ou occupé. Réessayez",
    ),
    (
        "torrent status temporarily unavailable",
        "état du torrent temporairement indisponible",
    ),
    (
        "too many clients are reading events; retry later",
        "trop de clients lisent les événements. Réessayez plus tard",
    ),
    (
        "expected a v1 magnet, info hash, http(s) link to a .torrent file, or torrent body",
        "indiquez un lien magnet v1, un info hash, un lien HTTP(S) vers un fichier .torrent ou le contenu du torrent",
    ),
    (
        "category must be movie, series, music, other or none",
        "category doit valoir movie, series, music, other ou none",
    ),
    (
        "limit must be a whole number (at most 100 are returned)",
        "limit doit être un entier (100 résultats maximum)",
    ),
    (
        "send a JSON object with valid category or artwork fields",
        "envoyez un objet JSON avec des champs valides pour la catégorie ou les illustrations",
    ),
    (
        "Titles must be at most 512 bytes without control characters. URLs must be absolute HTTP(S) URLs without credentials and at most 2048 bytes.",
        "Les titres sont limités à 512 octets, sans caractères de contrôle. Les URL doivent être des adresses HTTP(S) absolues sans identifiants, de 2048 octets maximum.",
    ),
    (
        "torrent details could not be saved; retry",
        "impossible d’enregistrer les détails du torrent. Réessayez",
    ),
    (
        "no magnet add is running or recently failed for this info hash",
        "pour cet info hash, aucun ajout par lien magnet n’est en cours ou n’a échoué récemment",
    ),
    (
        "torrent removal could not be committed; retry",
        "impossible de finaliser la suppression du torrent. Réessayez",
    ),
    (
        "four pieces of this torrent exceed the server's payload memory limit (the cache size, or 256 MiB if larger)",
        "quatre morceaux de ce torrent dépassent la limite de mémoire du serveur pour les données (la plus grande valeur entre la taille du cache et 256 MiB)",
    ),
    (
        "torrent metadata is still resolving or registration is temporarily unavailable; retry",
        "la récupération des métadonnées du torrent est en cours ou l’enregistrement est temporairement indisponible. Réessayez",
    ),
    (
        "no peer sent the torrent's metadata within the metadata timeout; try again later or upload the .torrent file",
        "aucun pair n’a envoyé les métadonnées du torrent dans le délai imparti. Réessayez plus tard ou envoyez le fichier .torrent",
    ),
    (
        "the torrent's metadata could not be fetched from peers; try again later or upload the .torrent file",
        "impossible de récupérer les métadonnées du torrent auprès des pairs. Réessayez plus tard ou envoyez le fichier .torrent",
    ),
    (
        "the torrent file is not valid BitTorrent v1 metainfo",
        "le fichier torrent ne contient pas de métadonnées BitTorrent v1 valides",
    ),
    (
        "the add was cancelled before the torrent's metadata arrived",
        "l’ajout a été annulé avant la réception des métadonnées du torrent",
    ),
    (
        "adding the torrent failed unexpectedly; see the server log",
        "erreur inattendue lors de l’ajout du torrent. Consultez le journal du serveur",
    ),
    (
        "could not read the torrent request body or it exceeds the request limit",
        "le corps de la requête du torrent est illisible ou dépasse la taille maximale",
    ),
    (
        "use application/json, application/x-bittorrent or multipart/form-data",
        "utilisez application/json, application/x-bittorrent ou multipart/form-data",
    ),
    (
        "send Content-Type: application/json",
        "envoyez l’en-tête Content-Type: application/json",
    ),
    (
        "send Content-Type: application/json (the body may be empty)",
        "envoyez l’en-tête Content-Type: application/json (le corps peut être vide)",
    ),
    (
        "send a JSON object with link and optional file, start_bytes, prebuffer_seconds (0 or more, or \"auto\"), ttl_seconds and wait_seconds (0 to 120)",
        "envoyez un objet JSON avec link et, si nécessaire, file, start_bytes, prebuffer_seconds (0 ou plus, ou « auto »), ttl_seconds et wait_seconds (de 0 à 120)",
    ),
    (
        "send a JSON object with optional file and ttl_seconds",
        "envoyez un objet JSON avec les champs facultatifs file et ttl_seconds",
    ),
    (
        "send a JSON object with position_ms and an optional duration_ms, in milliseconds",
        "envoyez un objet JSON avec position_ms et, si nécessaire, duration_ms, en millisecondes",
    ),
    (
        "send no body or a JSON object with optional start_bytes (below the file size) and seconds (non-negative, or \"auto\")",
        "laissez le corps vide ou envoyez un objet JSON avec les champs facultatifs start_bytes (inférieur à la taille du fichier) et seconds (0 ou plus, ou « auto »)",
    ),
    (
        "send no body or a JSON object",
        "laissez le corps vide ou envoyez un objet JSON",
    ),
    (
        "ttl_seconds must be between 1 and 43200",
        "ttl_seconds doit être compris entre 1 et 43200",
    ),
    (
        "no prebuffer session for this file",
        "aucune session de préchargement pour ce fichier",
    ),
    (
        "the torrent already has four prebuffer sessions of callers' own; cancel one or wait for one to end",
        "ce torrent a déjà quatre sessions de préchargement lancées par des clients. Annulez-en une ou attendez qu’une session se termine",
    ),
    (
        "resume positions are kept only with persistence on",
        "les positions de reprise sont conservées uniquement si la persistance est activée",
    ),
    (
        "the store could not save the resume position; retry",
        "impossible d’enregistrer la position de reprise. Réessayez",
    ),
    (
        "sort is hash, name, added or size; order is asc or desc; limit is 1 to 500; cursor must come from X-Next-Cursor of the same sort and order",
        "sort doit valoir hash, name, added ou size, order doit valoir asc ou desc et limit doit être compris entre 1 et 500. Utilisez pour cursor la valeur de X-Next-Cursor avec les mêmes paramètres sort et order",
    ),
    (
        "send a JSON object with only cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib and update_check",
        "envoyez un objet JSON contenant uniquement cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib et update_check",
    ),
    (
        "Persistence is off, so engine settings cannot be saved.",
        "La persistance est désactivée. Impossible d’enregistrer les paramètres du moteur.",
    ),
    (
        "Could not save the settings. Try again.",
        "Impossible d’enregistrer les paramètres. Réessayez.",
    ),
    (
        "this host cannot restart the engine; restart seedpipe instead",
        "cet hôte ne peut pas redémarrer le moteur. Redémarrez seedpipe",
    ),
    (
        "this host manages the server's lifecycle; stop it there",
        "cet hôte gère le cycle de vie du serveur. Arrêtez le serveur depuis cet hôte",
    ),
    (
        "the server could not generate a pairing code",
        "le serveur n’a pas pu générer de code d’association",
    ),
    (
        "use a loopback connection or authenticated HTTPS for management",
        "pour la gestion, utilisez une connexion locale de bouclage ou HTTPS avec authentification",
    ),
    (
        "access was denied; wait before asking again",
        "accès refusé. Patientez avant de refaire une demande",
    ),
    (
        "the last access request from this device still waits for an answer; wait a few seconds before asking again",
        "la dernière demande d’accès de cet appareil attend encore une réponse. Patientez quelques secondes avant de refaire une demande",
    ),
    (
        "too many apps are asking for access; answer them or wait a few minutes",
        "trop d’applications demandent l’accès. Répondez aux demandes ou patientez quelques minutes",
    ),
    (
        "the server could not make an access request",
        "le serveur n’a pas pu créer de demande d’accès",
    ),
    (
        "this access request has expired or was already answered; ask again",
        "cette demande d’accès a expiré ou a déjà reçu une réponse. Faites une nouvelle demande",
    ),
    (
        "this request has expired or was already answered",
        "cette demande a expiré ou a déjà reçu une réponse",
    ),
    (
        "send a small JSON object as the API reference describes",
        "envoyez un petit objet JSON conforme à la documentation de l’API",
    ),
    (
        "the pairing code is wrong, used or expired; issue a new one",
        "le code d’association est incorrect, déjà utilisé ou expiré. Générez-en un nouveau",
    ),
    (
        "wait a second before trying another code",
        "attendez une seconde avant d’essayer un autre code",
    ),
    (
        "wait a second before trying another token",
        "attendez une seconde avant d’essayer un autre jeton",
    ),
    (
        "a valid Seedpipe credential is required",
        "un identifiant Seedpipe valide est requis",
    ),
    (
        "without a token, torrents are added only through localhost or a loopback address; set a token to use another",
        "sans jeton, l’ajout de torrents est limité à localhost et aux adresses de bouclage. Définissez un jeton pour utiliser une autre adresse",
    ),
    (
        "cross-site requests cannot change this server without a token",
        "sans jeton, les requêtes provenant d’autres sites ne peuvent pas modifier ce serveur",
    ),
    (
        "without a token, the API answers only to localhost or an IP address; set a token to use a host name",
        "sans jeton, l’API répond uniquement sur localhost ou une adresse IP. Définissez un jeton pour utiliser un nom d’hôte",
    ),
    (
        "without a token, playback answers only to IP addresses, localhost, local names and names allowed with --allow-host",
        "sans jeton, la lecture est limitée aux adresses IP, à localhost, aux noms locaux et aux noms autorisés avec --allow-host",
    ),
    (
        "too many .torrent fetches at once; try again",
        "trop de téléchargements simultanés de fichiers .torrent. Réessayez",
    ),
    (
        "fetching .torrent files is shut down",
        "le téléchargement de fichiers .torrent est arrêté",
    ),
    (
        "no HTTP client for .torrent links",
        "aucun client HTTP disponible pour les liens .torrent",
    ),
    (
        "this server cannot fetch .torrent links over its configured network path",
        "la configuration réseau de ce serveur ne permet pas de récupérer les fichiers à partir de liens .torrent",
    ),
    (
        "the .torrent link did not answer in time",
        "le lien .torrent n’a pas répondu à temps",
    ),
    (
        "the .torrent link could not be reached",
        "lien .torrent inaccessible",
    ),
    (
        "the .torrent link redirected nowhere",
        "le lien .torrent redirige vers une destination vide",
    ),
    (
        "the .torrent link made too many redirects, or one off HTTP",
        "le lien .torrent a entraîné trop de redirections ou une redirection hors HTTP",
    ),
    (
        "the .torrent link answered with an error status",
        "le lien .torrent a renvoyé un code d’erreur",
    ),
    (
        "the .torrent link is larger than a .torrent file can be (16 MiB)",
        "le contenu du lien .torrent dépasse la taille maximale d’un fichier .torrent (16 MiB)",
    ),
    (
        "the .torrent download was cut short",
        "le téléchargement du fichier .torrent a été interrompu",
    ),
    (
        "the .torrent link did not answer with a .torrent file",
        "le lien .torrent n’a pas renvoyé de fichier .torrent",
    ),
    (
        "the torrent failed; remove it and add it again",
        "le torrent a rencontré une erreur. Supprimez-le et ajoutez-le à nouveau",
    ),
    // Engine settings that fail validation (EngineSettings::validate).
    (
        "{} must be between {} and {}.",
        "La valeur de « {0t} » doit être comprise entre {1} et {2t}.",
    ),
    ("Memory cache", "Cache en mémoire"),
    ("Cache burst", "Extension temporaire du cache"),
    (
        "Cache burst (0 for off)",
        "Extension temporaire du cache (0 pour désactiver)",
    ),
    ("Peers per torrent", "Pairs par torrent"),
    ("Stall timeout", "Délai de blocage"),
    (
        "Download limit (0 for none)",
        "Débit maximal en réception (0 pour illimité)",
    ),
    (
        "Upload limit (0 for none)",
        "Débit maximal en envoi (0 pour illimité)",
    ),
    ("{n} seconds", "{0} {0:seconde|secondes}"),
    // Network access (network_access.rs), which the console shows too.
    (
        "Network access settings are open only to apps on this device.",
        "Seules les applications de cet appareil ont accès aux paramètres d’accès réseau.",
    ),
    (
        "Network access settings are unavailable.",
        "Les paramètres d’accès réseau sont indisponibles.",
    ),
    (
        "The certificate has expired. Import a new one.",
        "Le certificat a expiré. Importez-en un nouveau.",
    ),
    (
        "The certificate is not valid yet. Check the date on this device.",
        "Le certificat n’est pas encore valide. Vérifiez la date de cet appareil.",
    ),
    (
        "Could not read the saved network settings.",
        "Impossible de lire les paramètres réseau enregistrés.",
    ),
    (
        "Could not apply the network settings.",
        "Impossible d’appliquer les paramètres réseau.",
    ),
    (
        "Could not save the network settings.",
        "Impossible d’enregistrer les paramètres réseau.",
    ),
    (
        "Could not listen on HTTPS port {n} ({}).",
        "Impossible d’écouter sur le port HTTPS {0} ({1}).",
    ),
    (
        "Enter an HTTPS port from 1 to 65535.",
        "Saisissez un port HTTPS entre 1 et 65535.",
    ),
    (
        "Enter a hostname or IP address without a port.",
        "Saisissez un nom d’hôte ou une adresse IP sans port.",
    ),
    (
        "Enter at most {n} web origins.",
        "Saisissez au maximum {0} {0:origine web|origines web}.",
    ),
    (
        "Enter exact web origins for HTTPS. Wildcards are unavailable.",
        "Indiquez les origines web exactes pour HTTPS. Les caractères génériques ne sont pas acceptés.",
    ),
    (
        "Import both the certificate chain and its private key.",
        "Importez la chaîne de certificats et sa clé privée.",
    ),
    (
        "Each PEM file must be at most 64 KiB.",
        "Chaque fichier PEM est limité à 64 KiB.",
    ),
    (
        "Could not read the PEM certificate chain.",
        "Impossible de lire la chaîne de certificats PEM.",
    ),
    (
        "Import a PEM certificate chain to enable HTTPS.",
        "Importez une chaîne de certificats PEM pour activer HTTPS.",
    ),
    (
        "Enter a valid HTTPS hostname.",
        "Saisissez un nom d’hôte HTTPS valide.",
    ),
    (
        "Could not read the leaf certificate.",
        "Impossible de lire le certificat final.",
    ),
    (
        "The certificate does not cover this hostname.",
        "Le certificat ne couvre pas ce nom d’hôte.",
    ),
    (
        "Enter the hostname if the certificate does not have a single non-wildcard DNS name.",
        "Indiquez le nom d’hôte si le certificat ne contient pas exactement un nom DNS sans caractère générique.",
    ),
    (
        "Import an unencrypted PEM private key.",
        "Importez une clé privée PEM non chiffrée.",
    ),
    (
        "The private key does not match the certificate or uses an unsupported algorithm.",
        "La clé privée ne correspond pas au certificat ou utilise un algorithme non pris en charge.",
    ),
];

/// The web console.
#[cfg(feature = "web-ui")]
pub(super) const UI: &[(&str, &str)] = &[
    // Page titles (translated only whole) and the frame.
    ("Library · seedpipe", "Bibliothèque · seedpipe"),
    ("Settings · seedpipe", "Paramètres · seedpipe"),
    ("Sign in · seedpipe", "Connexion · seedpipe"),
    ("Skip to content", "Aller au contenu"),
    ("Main navigation", "Navigation principale"),
    ("Library", "Bibliothèque"),
    ("Settings", "Paramètres"),
    ("API reference", "Documentation de l’API"),
    ("Sign out", "Se déconnecter"),
    ("Language", "Langue"),
    // Access requests.
    ("asks for access.", "demande l’accès."),
    (
        "Allow it only if you asked for it and it shows the number",
        "N’autorisez l’accès que si vous avez lancé la demande et que l’application affiche le numéro",
    ),
    (
        "It can then manage torrents and settings.",
        "L’application pourra alors gérer les torrents et les paramètres.",
    ),
    (
        "This also turns on Control from network: any device on this network that has the token can then manage seedpipe. The token travels unencrypted, so allow it only on a network you trust.",
        "Cela active aussi le contrôle réseau. Tout appareil de ce réseau disposant du jeton pourra gérer seedpipe. Le jeton circule en clair. N’autorisez l’accès que sur un réseau de confiance.",
    ),
    ("Don't allow", "Refuser"),
    ("Allow", "Autoriser"),
    ("Access allowed.", "Accès autorisé."),
    (
        "Access allowed. Control from network is on now.",
        "Accès autorisé. Le contrôle réseau est maintenant activé.",
    ),
    ("Access denied.", "Accès refusé."),
    (
        "This request has expired or was already answered.",
        "Cette demande a expiré ou a déjà reçu une réponse.",
    ),
    // Sign-in.
    ("Sign in to seedpipe", "Se connecter à seedpipe"),
    ("Management token", "Jeton de gestion"),
    (
        "Shown on your TV under Phone, or set with",
        "Affiché sur votre téléviseur sous « Téléphone » ou défini avec",
    ),
    ("on the daemon.", "au lancement du service."),
    ("Sign in", "Se connecter"),
    ("Or a pairing code", "Ou utiliser un code d’association"),
    ("Scan the QR code that", "Scannez le code QR affiché par"),
    (
        "prints, or type its code. A code works once, for five minutes.",
        "ou saisissez le code manuellement. Il est valable cinq minutes et ne peut servir qu’une fois.",
    ),
    ("Pair this device", "Associer cet appareil"),
    (
        "The management token was rejected.",
        "Le jeton de gestion a été refusé.",
    ),
    (
        "The pairing code was rejected: it is wrong, used or expired. Run seedpipe pair for a new one.",
        "Le code d’association est incorrect, déjà utilisé ou expiré. Exécutez seedpipe pair pour en obtenir un nouveau.",
    ),
    (
        "Too many sign-in attempts from this device. Wait a moment and try again.",
        "Trop de tentatives de connexion depuis cet appareil. Patientez un instant et réessayez.",
    ),
    // The library page.
    ("Now streaming", "Diffusion en cours"),
    ("Paste link", "Coller un lien"),
    ("Add torrent", "Ajouter un torrent"),
    ("Adding torrent…", "Ajout du torrent…"),
    (
        "Live updates stopped, so this page may be out of date.",
        "Les mises à jour en direct ont cessé. Cette page n’est peut-être plus à jour.",
    ),
    ("Reload", "Actualiser"),
    ("is out.", "est disponible."),
    ("What's new", "Nouveautés"),
    (
        "Update it the way you installed it; on the TV, Settings &gt; About &gt; Check for updates installs it or names the file to install.",
        "Utilisez la même méthode que pour l’installation. Sur le téléviseur, ouvrez Paramètres › À propos › Rechercher des mises à jour pour installer la mise à jour ou connaître le fichier à installer.",
    ),
    ("Dismiss", "Masquer"),
    ("Drop a", "Glissez un fichier"),
    ("file anywhere or", "sur la page ou"),
    ("choose one", "choisissez-en un"),
    (
        ", or paste a magnet link with",
        ", ou collez un lien magnet avec",
    ),
    ("Search torrents", "Rechercher des torrents"),
    (
        "Title, torrent name or info hash",
        "Titre, nom du torrent ou info hash",
    ),
    ("Sort", "Trier"),
    ("Apply", "Appliquer"),
    ("Filter by category", "Filtrer par catégorie"),
    ("All", "Tous"),
    ("No category", "Sans catégorie"),
    ("Movie", "Film"),
    ("Series", "Série"),
    ("Music", "Musique"),
    ("Other", "Autre"),
    ("Newest first", "Plus récents d’abord"),
    ("Name", "Nom"),
    ("Largest first", "Plus volumineux d’abord"),
    ("Files", "Fichiers"),
    ("Playlist link (.m3u)", "Lien de la liste de lecture (.m3u)"),
    ("Copy magnet link", "Copier le lien magnet"),
    ("Description page", "Page de description"),
    ("Edit details", "Modifier les détails"),
    ("Debug report", "Rapport de diagnostic"),
    ("Remove…", "Supprimer…"),
    ("Close add torrent", "Fermer la fenêtre d’ajout de torrent"),
    ("Close", "Fermer"),
    ("Close dialog", "Fermer la boîte de dialogue"),
    ("Loading…", "Chargement…"),
    (
        "Could not load this. Check the connection, then close this and try again.",
        "Échec du chargement. Vérifiez la connexion, fermez cette fenêtre et réessayez.",
    ),
    (
        "The server refused that request (",
        "Le serveur a refusé la requête (",
    ),
    (
        "). Reload the page and try again.",
        "). Actualisez la page et réessayez.",
    ),
    (
        "Could not reach Seedpipe. Check the connection and try again.",
        "Impossible de joindre Seedpipe. Vérifiez la connexion et réessayez.",
    ),
    ("No torrents yet", "Aucun torrent pour le moment"),
    (
        "Add a magnet link, info hash or .torrent file to get started.",
        "Pour commencer, ajoutez un lien magnet, un info hash ou un fichier .torrent.",
    ),
    (
        "No torrents match your filters.",
        "Aucun torrent ne correspond à vos filtres.",
    ),
    ("Clear filters", "Effacer les filtres"),
    ("{n} torrents", "{0} {0:torrent|torrents}"),
    ("{n} torrent", "{0} {0:torrent|torrents}"),
    ("{n} seeders", "{0} {0:source|sources}"),
    ("{n} seeder", "{0} {0:source|sources}"),
    ("{n} peers", "{0} {0:pair|pairs}"),
    ("New", "Nouveau"),
    ("Continue watching", "Reprendre la lecture"),
    (", play from the start", ", lire depuis le début"),
    (
        "Removed from Continue watching.",
        "Retiré de « Reprendre la lecture ».",
    ),
    // Card states.
    ("Playing", "Lecture en cours"),
    (
        "A player is streaming from this torrent.",
        "Un fichier de ce torrent est en cours de lecture.",
    ),
    ("Buffering", "Mise en mémoire tampon"),
    (
        "Getting the start of a file ready to play.",
        "Préparation du début du fichier pour la lecture.",
    ),
    ("Slow", "Lent"),
    (
        "The download is slower than the video needs.",
        "Le débit de téléchargement est insuffisant pour la vidéo.",
    ),
    ("Idle", "En veille"),
    (
        "Resting to save resources. It wakes when you press play.",
        "Le torrent est en veille pour économiser les ressources. Il se réveillera au lancement de la lecture.",
    ),
    ("Looking for peers", "Recherche de pairs"),
    (
        "Loaded, but no peers are connected yet, so nothing can download.",
        "Le torrent est chargé, mais aucun pair n’est encore connecté. Le téléchargement ne peut pas commencer.",
    ),
    ("Ready to play", "Prêt à lire"),
    (
        "Loaded and connected to the swarm.",
        "Torrent chargé et connecté à l’essaim.",
    ),
    ("Not started", "Non démarré"),
    (
        "Temporary · removed when idle",
        "Temporaire · supprimé après inactivité",
    ),
    (
        "Not saved in the library and saves no positions: removed 5 minutes after nothing plays from it. Keep saves it.",
        "Ce torrent ne figure pas dans la bibliothèque et ne mémorise aucune position. Il sera supprimé après 5 minutes sans lecture. Sélectionnez « Conserver » pour l’enregistrer.",
    ),
    ("Keep", "Conserver"),
    (
        "Kept in the library.",
        "Torrent conservé dans la bibliothèque.",
    ),
    (
        "Could not keep the torrent",
        "Impossible de conserver le torrent",
    ),
    (
        "Saved in the library. It starts when you press play.",
        "Enregistré dans la bibliothèque. Le torrent démarrera au lancement de la lecture.",
    ),
    // Card and file controls.
    (
        "Resume or start over {}",
        "Reprendre ou recommencer la lecture de {0}",
    ),
    (
        "Choose a file to play from {}",
        "Choisir un fichier à lire dans {0}",
    ),
    ("Copy stream link for {}", "Copier le lien du flux de {0}"),
    (
        "Copy playlist link for {}",
        "Copier le lien de la liste de lecture de {0}",
    ),
    ("Copy stream link", "Copier le lien du flux"),
    (
        "Copy playlist link",
        "Copier le lien de la liste de lecture",
    ),
    ("More actions for {}", "Autres actions pour {0}"),
    ("Watch in browser: {}", "Regarder {0} dans le navigateur"),
    ("Watch in browser", "Regarder dans le navigateur"),
    ("Start over {}", "Recommencer la lecture de {0}"),
    ("Start over", "Recommencer"),
    ("Resume {n}, {}", "Reprendre la lecture de {1} à {0}"),
    ("Resume {n}", "Reprendre à {0}"),
    ("Play all", "Tout lire"),
    ("Play {}", "Lire {0}"),
    ("Play", "Lire"),
    ("Forget where it stopped", "Oublier la position de lecture"),
    (
        "Forget where {} stopped",
        "Oublier la position de lecture de {0}",
    ),
    ("Watched", "Vu"),
    ("Stopped at {n} of {n}", "Lecture arrêtée à {0} sur {1}"),
    ("Stopped at {n}", "Lecture arrêtée à {0}"),
    ("Watched to about {n}%", "Lecture à environ {0} %"),
    ("Other files", "Autres fichiers"),
    ("Subtitles:", "Sous-titres :"),
    ("Stream link: {}", "Lien du flux de {0}"),
    ("Stream link", "Lien du flux"),
    // The torrent's page and the player.
    ("Peers", "Pairs"),
    (
        "{n} connected, {n} seeding, {n} known",
        "{0} {0:connecté|connectés}, {1} {1:source|sources}, {2} {2:connu|connus}",
    ),
    ("Playlist (.m3u)", "Liste de lecture (.m3u)"),
    ("Size", "Taille"),
    ("{b} in {n} files", "{0} dans {1} {1:fichier|fichiers}"),
    ("{b} in {n} file", "{0} dans {1} {1:fichier|fichiers}"),
    ("Added", "Date d’ajout"),
    ("Info hash", "Info hash"),
    ("Magnet link", "Lien magnet"),
    ("Back to the library", "Retour à la bibliothèque"),
    ("No debug report", "Aucun rapport de diagnostic"),
    ("Not in the library", "Absent de la bibliothèque"),
    (
        "This torrent is not in the library. It may have been removed.",
        "Ce torrent ne figure pas dans la bibliothèque. Il a peut-être été supprimé.",
    ),
    (
        "This torrent is not in the library.",
        "Ce torrent ne figure pas dans la bibliothèque.",
    ),
    ("Cannot play this here", "Lecture impossible ici"),
    (
        "Browsers play MP4, WebM and Ogg video and common audio files. Open the torrent's page for a stream link to use in an app.",
        "Les navigateurs lisent les vidéos MP4, WebM et Ogg et les fichiers audio courants. Ouvrez la page du torrent pour obtenir un lien de flux à utiliser dans une application.",
    ),
    (
        "This torrent is not loaded right now, so there is no report. Play something from it, then try again.",
        "Ce torrent n’est pas chargé actuellement. Aucun rapport n’est disponible. Lancez la lecture d’un fichier du torrent et réessayez.",
    ),
    (
        "The torrent is busy. Go back and try again in a moment.",
        "Le torrent est occupé. Revenez en arrière et réessayez dans un instant.",
    ),
    ("Resumes at", "Reprise à"),
    (
        ". If your player starts at the beginning, jump to {}.",
        ". Si votre lecteur démarre au début, avancez jusqu’à {0}.",
    ),
    (
        "This browser cannot play it here.",
        "Ce navigateur ne peut pas lire ce fichier ici.",
    ),
    ("Open the stream", "Ouvrir le flux"),
    (
        "Not playing, or no sound? Some codecs play only in an app such as VLC: give it the",
        "La lecture ne démarre pas ou le son est absent ? Certains codecs nécessitent une application comme VLC. Ouvrez-y le",
    ),
    ("stream link", "lien du flux"),
    // Dialogs.
    ("Edit torrent details", "Modifier les détails du torrent"),
    ("Category", "Catégorie"),
    ("Title", "Titre"),
    ("Original title", "Titre original"),
    ("Optional", "Facultatif"),
    ("Poster URL", "URL de l’affiche"),
    ("Poster preview", "Aperçu de l’affiche"),
    ("Description URL", "URL de la description"),
    ("Save details", "Enregistrer les détails"),
    ("Saving…", "Enregistrement…"),
    ("Cancel", "Annuler"),
    ("Remove", "Supprimer"),
    (
        "? Any open streams for this torrent will stop.",
        "? Tous les flux ouverts pour ce torrent seront interrompus.",
    ),
    ("Remove torrent", "Supprimer le torrent"),
    ("Remove all", "Tout supprimer"),
    (
        "Remove {n} torrents?",
        "Supprimer {0} {0:torrent|torrents} ?",
    ),
    (
        "Remove {n} torrent?",
        "Supprimer {0} {0:torrent|torrents} ?",
    ),
    (
        "Any open streams for these torrents will stop.",
        "Tous les flux ouverts de ces torrents s’arrêteront.",
    ),
    ("no trackers", "aucun tracker"),
    ("{n} trackers", "{0} {0:tracker|trackers}"),
    ("1 tracker", "1 tracker"),
    (
        "This browser could not copy automatically. The link is selected: press",
        "La copie automatique a échoué. Le lien est sélectionné. Appuyez sur",
    ),
    (
        ", or long-press it on a phone.",
        ", ou faites un appui long sur le lien sur un téléphone.",
    ),
    ("Copy again", "Copier à nouveau"),
    ("Magnet link copied.", "Lien magnet copié."),
    (
        "Selected. Copy it with your keyboard.",
        "Lien sélectionné. Copiez-le avec le clavier.",
    ),
    (
        "Stream URL for your player",
        "URL du flux pour votre lecteur",
    ),
    (
        "Playlist URL for your player",
        "URL de la liste de lecture pour votre lecteur",
    ),
    ("M3U playlist", "Liste de lecture M3U"),
    (
        "This link works on this device. For another device, set a reachable playback address in",
        "Ce lien fonctionne sur cet appareil. Pour un autre appareil, indiquez une adresse de lecture accessible dans les",
    ),
    ("Expires in {n} hours.", "Expire dans {0} {0:heure|heures}."),
    ("Expires in {n} hour.", "Expire dans {0} {0:heure|heures}."),
    (
        "Expires in {n} minutes.",
        "Expire dans {0} {0:minute|minutes}.",
    ),
    (
        "Expires in {n} minute.",
        "Expire dans {0} {0:minute|minutes}.",
    ),
    (
        "Expires in {n} seconds.",
        "Expire dans {0} {0:seconde|secondes}.",
    ),
    (
        "Expires in {n} second.",
        "Expire dans {0} {0:seconde|secondes}.",
    ),
    ("Back to files", "Retour aux fichiers"),
    ("Share…", "Partager…"),
    ("Audio track", "Piste audio"),
    ("Fullscreen", "Plein écran"),
    ("Next file", "Fichier suivant"),
    ("Next:", "À suivre :"),
    ("Media player", "Lecteur multimédia"),
    ("Movie position", "Position dans le film"),
    ("Mute", "Couper le son"),
    (
        "Open the original stream in an app",
        "Ouvrir le flux d’origine dans une application",
    ),
    ("PiP", "Incrustation"),
    ("Picture-in-picture", "Incrustation d’image"),
    ("Playback speed", "Vitesse de lecture"),
    ("Torrent statistics", "Statistiques du torrent"),
    ("Media info", "Informations sur le média"),
    ("Download speed", "Débit en réception"),
    ("Upload speed", "Débit en envoi"),
    ("Connected seeders", "Sources connectées"),
    ("Connected peers", "Pairs connectés"),
    ("File size", "Taille du fichier"),
    ("Torrent size", "Taille du torrent"),
    (
        "Downloaded this session",
        "Données téléchargées pendant cette session",
    ),
    ("Pieces in memory", "Morceaux en mémoire"),
    ("File format", "Format du fichier"),
    ("Duration", "Durée"),
    ("Resolution", "Résolution"),
    ("Subtitles off", "Sous-titres désactivés"),
    ("Subtitles", "Sous-titres"),
    ("Volume", "Volume"),
    ("Open in VLC", "Ouvrir dans VLC"),
    ("Copy link", "Copier le lien"),
    ("Link copied.", "Lien copié."),
    ("Copied ✓", "Copié ✓"),
    (
        "Paste it into your media player’s network stream field.",
        "Collez ce lien dans le champ du flux réseau de votre lecteur multimédia.",
    ),
    // Buffering and stream statistics.
    ("Starting to buffer…", "Début de la mise en mémoire tampon…"),
    ("Buffering ended.", "Mise en mémoire tampon terminée."),
    (
        "Buffered {b} · ready to play.",
        "{0} en mémoire tampon · lecture prête.",
    ),
    (
        "Buffering {n}% · {b} of {b}",
        "Mise en mémoire tampon à {0} % · {1} sur {2}",
    ),
    ("Buffering {n}%", "Mise en mémoire tampon à {0} %"),
    ("{b} of {b}", "{0} sur {1}"),
    ("about {n} s left", "encore environ {0} s"),
    ("Auto: {n} s", "Auto · {0} s"),
    ("Auto: measuring", "Auto · mesure en cours"),
    (
        "Memory holds {n} s of the {n} s asked. A larger Memory cache in Settings holds more.",
        "La mémoire peut contenir {0} s sur les {1} s demandées. Augmentez le cache en mémoire dans les paramètres pour en stocker davantage.",
    ),
    ("Open Settings", "Ouvrir les paramètres"),
    (
        "Wait for buffering to finish for smooth start.",
        "Pour une lecture fluide dès le début, attendez la fin de la mise en mémoire tampon.",
    ),
    (
        "Buffering progress",
        "Progression de la mise en mémoire tampon",
    ),
    (
        "Still loading the torrent…",
        "Chargement du torrent en cours…",
    ),
    ("Download {b}/s", "Réception à {0}/s"),
    ("needs {b}/s", "débit requis de {0}/s"),
    ("media rate not known yet", "débit du média encore inconnu"),
    (
        "↓ {b}/s torrent download",
        "↓ {0}/s en réception pour le torrent",
    ),
    (
        "server buffer {} / {} target",
        "tampon du serveur {0} / objectif {1}",
    ),
    ("server buffer {}", "tampon du serveur {0}"),
    ("{b} served", "{0} transmis"),
    (
        "Server buffer {n} percent of target",
        "Tampon du serveur à {0} % de l’objectif",
    ),
    ("Slow connection", "Connexion lente"),
    ("Marginal speed", "Débit limite"),
    ("Speed OK", "Débit suffisant"),
    (
        "Connection too slow for smooth playback",
        "Connexion trop lente pour une lecture fluide",
    ),
    (
        "No peers found yet, so nothing is downloading. Check the DHT and port settings.",
        "Téléchargement en attente faute de pairs. Vérifiez les paramètres de la DHT et du port.",
    ),
    (
        "No peers yet, so nothing downloads.",
        "Téléchargement en attente faute de pairs.",
    ),
    ("Check settings", "Vérifier les paramètres"),
    ("File {n}", "Fichier {0}"),
    ("Reader paused", "Lecteur en pause"),
    ("Stalled", "Bloqué"),
    ("Waiting", "En attente"),
    ("Serving", "Diffusion en cours"),
    ("Playback link for {}", "Lien de lecture de {0}"),
    ("Playback link", "Lien de lecture"),
    ("Show the playback link", "Afficher le lien de lecture"),
    (
        "Stream statistics temporarily unavailable.",
        "Statistiques du flux temporairement indisponibles.",
    ),
    (
        "Stop buffering {}",
        "Arrêter la mise en mémoire tampon de {0}",
    ),
    ("Stop buffering", "Arrêter la mise en mémoire tampon"),
    ("Stop", "Arrêter"),
    ("Copy link for {}", "Copier le lien de {0}"),
    // Adding.
    (
        "Magnet link, info hash or .torrent link",
        "Lien magnet, info hash ou lien .torrent",
    ),
    ("or", "ou"),
    ("Upload a .torrent file", "Envoyer un fichier .torrent"),
    (
        "Title and artwork (optional)",
        "Titre et illustration (facultatifs)",
    ),
    ("Defaults to the torrent name", "Nom du torrent par défaut"),
    (
        "Could not get its details from peers. Add it again later, or upload the .torrent file.",
        "Impossible de récupérer les détails auprès des pairs. Ajoutez à nouveau le torrent plus tard ou envoyez le fichier .torrent.",
    ),
    (
        "Fetching details from peers…",
        "Récupération des détails auprès des pairs…",
    ),
    (
        "Could not read the upload form.",
        "Impossible de lire le formulaire d’envoi.",
    ),
    ("Torrent added.", "Torrent ajouté."),
    ("Torrent already registered.", "Torrent déjà enregistré."),
    (
        "Still fetching the torrent's details from peers. It appears in the library when they arrive.",
        "Récupération des détails du torrent auprès des pairs en cours. Le torrent apparaîtra dans la bibliothèque dès leur réception.",
    ),
    (
        "This file is not a valid .torrent file.",
        "Ce fichier n’est pas un fichier .torrent valide.",
    ),
    (
        "Enter a magnet link, a 40-character info hash or a link to a .torrent file, or choose a .torrent file (not both).",
        "Saisissez un lien magnet, un info hash de 40 caractères ou un lien vers un fichier .torrent, ou choisissez un fichier .torrent. Utilisez une seule méthode.",
    ),
    (
        "Could not download a .torrent file from that link. Check it opens, or download it and choose the file.",
        "Impossible de télécharger un fichier .torrent à partir de ce lien. Vérifiez que le lien s’ouvre ou téléchargez le fichier et sélectionnez-le.",
    ),
    (
        "Choose a category from the list.",
        "Choisissez une catégorie dans la liste.",
    ),
    (
        "Could not read the upload. A .torrent file can be at most 16 MiB.",
        "Impossible de lire le fichier envoyé. La taille maximale d’un fichier .torrent est de 16 MiB.",
    ),
    (
        "The server is busy. Try again in a moment.",
        "Le serveur est occupé. Réessayez dans un instant.",
    ),
    (
        "No peer sent the torrent's details in time. Try again later, or upload the .torrent file.",
        "Aucun pair n’a envoyé les détails du torrent à temps. Réessayez plus tard ou envoyez le fichier .torrent.",
    ),
    (
        "Could not get the torrent's details from peers. Try again later, or upload the .torrent file.",
        "Impossible de récupérer les détails du torrent auprès des pairs. Réessayez plus tard ou envoyez le fichier .torrent.",
    ),
    (
        "This torrent's pieces are too large for the server's memory limit. Raise the cache size in Settings.",
        "Les morceaux de ce torrent sont trop volumineux pour la mémoire allouée au serveur. Augmentez la taille du cache dans les paramètres.",
    ),
    (
        "Could not forget where it stopped. Try again.",
        "Impossible d’effacer la position de lecture. Réessayez.",
    ),
    (
        "Could not read the edit form.",
        "Impossible de lire le formulaire de modification.",
    ),
    ("Torrent details saved.", "Détails du torrent enregistrés."),
    ("Torrent removed.", "Torrent supprimé."),
    ("Torrents removed.", "Torrents supprimés."),
    ("This file is empty.", "Ce fichier est vide."),
    (
        "This file is no longer in the torrent.",
        "Ce fichier ne fait plus partie du torrent.",
    ),
    ("This torrent was removed.", "Ce torrent a été supprimé."),
    (
        "Buffering could not start. The link still plays.",
        "La mise en mémoire tampon n’a pas pu démarrer. Le lien de lecture reste utilisable.",
    ),
    // Settings.
    ("Settings sections", "Rubriques des paramètres"),
    ("Playback", "Lecture"),
    ("Network &amp; cache", "Réseau et cache"),
    ("Security &amp; access", "Sécurité et accès"),
    ("About", "À propos"),
    ("Version", "Version"),
    ("Commit", "Commit"),
    ("Commit date", "Date du commit"),
    ("Recent stops", "Arrêts récents"),
    ("Recent warnings", "Avertissements récents"),
    ("Previous run", "Exécution précédente"),
    ("not recorded", "non enregistré"),
    ("License", "Licence"),
    ("Privacy", "Confidentialité"),
    (
        "The developers collect no personal data.",
        "Les développeurs ne collectent aucune donnée personnelle.",
    ),
    ("Donate", "Faire un don"),
    (
        "seedpipe is free. Donations pay for development time and test devices.",
        "seedpipe est gratuit. Vos dons financent le temps de développement et les appareils de test.",
    ),
    ("Ways to donate", "Comment faire un don"),
    ("Updates", "Mises à jour"),
    ("is available.", "est disponible."),
    ("Up to date.", "À jour."),
    ("Not checked yet.", "Aucune vérification pour le moment."),
    (
        "Off. Turn it on in",
        "Vérification désactivée. Activez-la dans",
    ),
    ("Off.", "Vérification désactivée."),
    (
        "cannot send HTTP over the configured network path: {}",
        "la configuration réseau ne permet pas d’envoyer de requête HTTP ({0})",
    ),
    ("Checked just now.", "Vérification à l’instant."),
    (
        "Checked {n} minute ago.",
        "Vérification il y a {0} {0:minute|minutes}.",
    ),
    (
        "Checked {n} minutes ago.",
        "Vérification il y a {0} {0:minute|minutes}.",
    ),
    (
        "Checked {n} hour ago.",
        "Vérification il y a {0} {0:heure|heures}.",
    ),
    (
        "Checked {n} hours ago.",
        "Vérification il y a {0} {0:heure|heures}.",
    ),
    (
        "Checked {n} day ago.",
        "Vérification il y a {0} {0:jour|jours}.",
    ),
    (
        "Checked {n} days ago.",
        "Vérification il y a {0} {0:jour|jours}.",
    ),
    (
        "The last check failed: {}",
        "Échec de la dernière vérification ({0t})",
    ),
    // Why an update check failed (update.rs).
    (
        "GitHub did not answer in time",
        "GitHub n’a pas répondu à temps",
    ),
    ("GitHub could not be reached", "GitHub est inaccessible"),
    ("GitHub answered {n}", "GitHub a renvoyé le code {0}"),
    (
        "GitHub's answer is too large",
        "la réponse de GitHub est trop volumineuse",
    ),
    (
        "GitHub's answer was cut off",
        "la réponse de GitHub est incomplète",
    ),
    (
        "GitHub's answer names no release",
        "la réponse de GitHub ne mentionne aucune version",
    ),
    ("Live", "Immédiat"),
    ("applies right away", "s’applique immédiatement"),
    ("Restart", "Redémarrage"),
    (
        "set when the daemon starts",
        "défini au démarrage du service",
    ),
    ("Set at launch", "Défini au lancement"),
    (
        "fixed by a launch option",
        "imposé par une option de lancement",
    ),
    (
        "Engine settings that apply when it starts.",
        "Paramètres du moteur appliqués au démarrage.",
    ),
    ("Playback address", "Adresse de lecture"),
    (
        "The HTTP(S) address your player can reach. Leave blank to use the default.",
        "Adresse HTTP(S) accessible depuis votre lecteur. Laissez ce champ vide pour utiliser l’adresse par défaut.",
    ),
    ("Signed-link lifetime", "Durée de validité des liens signés"),
    ("minutes", "minutes"),
    ("{n} minutes", "{0} {0:minute|minutes}"),
    (
        "Up to {n} minutes. Applies when token authentication is enabled.",
        "Jusqu’à {0} {0:minute|minutes}. S’applique si l’authentification par jeton est activée.",
    ),
    ("Buffer before play", "Préchargement avant lecture"),
    (
        "How much video to load before the player opens. Auto waits just long enough for your connection: a few seconds when it is fast, longer when it is slow. Off starts at once but may pause early.",
        "Durée de vidéo à charger avant d’ouvrir le lecteur. Le mode Auto adapte l’attente à votre connexion. Quelques secondes suffisent si elle est rapide. Sans préchargement, la lecture démarre immédiatement mais risque de s’interrompre au début.",
    ),
    ("Auto", "Auto"),
    ("{n} s", "{0} s"),
    (
        "Save playback settings",
        "Enregistrer les paramètres de lecture",
    ),
    (
        "Changes apply to newly generated console links and are saved across restarts.",
        "Les changements s’appliquent aux nouveaux liens créés dans la console et sont conservés après redémarrage.",
    ),
    (
        "Changes apply to newly generated console links and reset when the daemon restarts.",
        "Les changements s’appliquent aux nouveaux liens créés dans la console et sont réinitialisés au redémarrage du service.",
    ),
    (
        "Link lifetime must be between 1 and {n} minutes.",
        "La durée de validité du lien doit être comprise entre 1 et {0} minutes.",
    ),
    (
        "Buffer before play must be Auto or between 0 and {n} seconds.",
        "Pour le préchargement avant lecture, choisissez Auto ou une durée de 0 à {0} secondes.",
    ),
    (
        "Enter an HTTP(S) origin with no path, query, credentials or fragment.",
        "Saisissez une origine HTTP(S) sans chemin, paramètres de requête, identifiants ni fragment.",
    ),
    (
        "Playback settings saved.",
        "Paramètres de lecture enregistrés.",
    ),
    (
        "Could not read the settings form.",
        "Impossible de lire le formulaire des paramètres.",
    ),
    ("Network access", "Accès réseau"),
    (
        "Server URL for web apps:",
        "URL du serveur pour les applications web :",
    ),
    ("Open HTTPS settings", "Ouvrir les paramètres HTTPS"),
    ("HTTPS is off.", "HTTPS est désactivé."),
    (
        "HTTPS is off. Open the console again from the TV’s Phone screen.",
        "HTTPS est désactivé. Rouvrez la console depuis l’écran « Téléphone » du téléviseur.",
    ),
    (
        "Certificate expires {} (UTC).",
        "Le certificat expire le {0} (UTC).",
    ),
    (
        "This page came over plain HTTP, so it does not take a private key. Use Network access in the TV app’s Settings, or open the HTTPS settings once HTTPS is on.",
        "Cette page a été chargée en HTTP non chiffré et n’accepte donc pas de clé privée. Utilisez « Accès réseau » dans les paramètres de l’application TV ou ouvrez les paramètres HTTPS une fois HTTPS activé.",
    ),
    ("Enable HTTPS", "Activer HTTPS"),
    ("Certificate hostname", "Nom d’hôte du certificat"),
    ("HTTPS port", "Port HTTPS"),
    ("Certificate chain (PEM)", "Chaîne de certificats (PEM)"),
    ("Private key (PEM)", "Clé privée (PEM)"),
    (
        "Import both PEM files to install or replace the certificate. Leave both blank to keep the current certificate.",
        "Importez les deux fichiers PEM pour installer ou remplacer le certificat. Laissez les deux champs vides pour conserver le certificat actuel.",
    ),
    (
        "Allowed web origins, one per line",
        "Origines web autorisées, une par ligne",
    ),
    ("Save network settings", "Enregistrer les paramètres réseau"),
    ("Network settings saved.", "Paramètres réseau enregistrés."),
    (
        "Use PEM files encoded as text.",
        "Utilisez des fichiers PEM au format texte.",
    ),
    ("Management token is", "Le jeton de gestion est"),
    ("on", "activé"),
    ("off", "désactivé"),
    (
        ". Sign-in is required and playback links are signed and expire.",
        ". La connexion est obligatoire. Les liens de lecture sont signés et ont une durée de validité limitée.",
    ),
    (
        ". Anyone who can reach this console can manage it; links do not expire. Start the daemon with",
        ". Toute personne ayant accès à cette console peut la gérer. Les liens n’expirent pas. Lancez le service avec",
    ),
    ("to require sign-in.", "pour exiger une connexion."),
    (
        "Sign-ins survive restarts until the token changes.",
        "Les sessions restent ouvertes après redémarrage tant que le jeton ne change pas.",
    ),
    (
        "Sign-ins end when the daemon restarts.",
        "Les sessions prennent fin au redémarrage du service.",
    ),
    (
        "Open to devices on your local network (IP addresses only), with sign-in. {}",
        "Accessible aux appareils de votre réseau local (adresses IP uniquement), avec authentification. {0t}",
    ),
    (
        "This computer only (loopback), with sign-in. {}",
        "Uniquement sur cet ordinateur (bouclage), avec authentification. {0t}",
    ),
    (
        "This computer only (loopback).",
        "Uniquement sur cet ordinateur (bouclage).",
    ),
    (
        "Yes. Torrents, resume positions and these settings survive restarts.",
        "Oui. Les torrents, les positions de reprise et ces paramètres sont conservés après redémarrage.",
    ),
    (
        "No. Persistence is off, so the library and these settings reset when the daemon restarts.",
        "Non. La persistance est désactivée. La bibliothèque et ces paramètres sont réinitialisés au redémarrage du service.",
    ),
    ("Web console", "Console web"),
    ("Saves library", "Conservation de la bibliothèque"),
    // Engine settings.
    ("Profile:", "Profil :"),
    (
        ". Leave a number blank to use the default.",
        ". Laissez un champ numérique vide pour utiliser la valeur par défaut.",
    ),
    (
        "Saved · restart to apply",
        "Enregistré · redémarrage requis",
    ),
    ("{} Set by", "{0t} Valeur imposée par"),
    ("Set by", "Valeur imposée par"),
    (
        "at launch, so it cannot be changed here.",
        "au lancement. Vous ne pouvez pas la modifier ici.",
    ),
    ("Applies at once", "Effet immédiat"),
    ("Default: {}", "Par défaut : {0t}"),
    ("Running: {}", "Valeur actuelle : {0t}"),
    ("Default", "Par défaut"),
    ("On", "Activé"),
    ("Off", "Désactivé"),
    (
        "Memory cache for video data",
        "Cache en mémoire pour les données vidéo",
    ),
    ("{n} MiB (auto)", "{0} MiB (auto)"),
    (
        "Cache burst while downloading flat out",
        "Extension temporaire du cache à plein débit",
    ),
    (
        "While a stream downloads as fast as peers send, the cache may grow to this in total, then shrinks back about 10 seconds after. Only as far as free memory allows. 0 turns it off.",
        "Quand un flux se télécharge au débit maximal des pairs, le cache peut atteindre cette taille totale si la mémoire libre le permet. Il retrouve sa taille normale environ 10 secondes après. Saisissez 0 pour désactiver cette extension.",
    ),
    (
        "How far ahead seedpipe can buffer. More smooths out slow peers but uses more RAM.",
        "Quantité de données que seedpipe peut charger à l’avance. Un cache plus grand compense la lenteur des pairs mais utilise davantage de mémoire vive.",
    ),
    ("peers", "pairs"),
    (
        "Connected peers to aim for.",
        "Nombre de pairs connectés visé.",
    ),
    ("BitTorrent port", "Port BitTorrent"),
    ("a free port", "un port libre"),
    (
        "Port peers connect to. 0 or blank picks a free port and keeps it across restarts while it stays free.",
        "Port de connexion des pairs. Saisissez 0 ou laissez ce champ vide pour choisir un port libre et le conserver après redémarrage tant qu’il reste disponible.",
    ),
    (
        "Port peers connect to. 0 or blank picks a free port at every start.",
        "Port de connexion des pairs. Saisissez 0 ou laissez ce champ vide pour choisir un port libre à chaque démarrage.",
    ),
    ("not listening", "aucun port en écoute"),
    ("seconds", "secondes"),
    (
        "A stream fails after waiting this long for data.",
        "Le flux s’interrompt si aucune donnée n’arrive dans ce délai.",
    ),
    ("none", "aucune limite"),
    ("Download limit", "Débit maximal en réception"),
    ("Upload limit", "Débit maximal en envoi"),
    (
        "{} 0 for none, else at least {n} KiB/s.",
        "{0t} Saisissez 0 pour un débit illimité ou au moins {1} KiB/s.",
    ),
    (
        "Most seedpipe downloads per second, over all torrents. Blocks a stream needs right away are let through first.",
        "Débit maximal de téléchargement de seedpipe, tous torrents confondus. Les blocs nécessaires à la lecture immédiate sont prioritaires.",
    ),
    (
        "Most seedpipe uploads per second, over all torrents.",
        "Débit maximal d’envoi de seedpipe, tous torrents confondus.",
    ),
    ("DHT peer discovery", "Recherche de pairs par DHT"),
    (
        "Find peers without trackers.",
        "Trouver des pairs sans tracker.",
    ),
    ("Public trackers", "Trackers publics"),
    (
        "Also ask a built-in list of public trackers for peers. Not while DHT is off, nor for private torrents once their file list is known.",
        "Interroger aussi une liste intégrée de trackers publics pour trouver des pairs. Cette option est sans effet si la DHT est désactivée ou, pour les torrents privés, dès que la liste des fichiers est connue.",
    ),
    ("UPnP port mapping", "Redirection de port UPnP"),
    (
        "Ask the router to forward the BitTorrent port so more peers can connect to you.",
        "Demander au routeur de rediriger le port BitTorrent pour permettre à davantage de pairs de se connecter.",
    ),
    (
        "NAT-PMP and PCP port mapping",
        "Redirection de port NAT-PMP et PCP",
    ),
    (
        "Ask the router to forward the BitTorrent port over NAT-PMP or PCP: one small message per hour.",
        "Demander au routeur de rediriger le port BitTorrent via NAT-PMP ou PCP à raison d’un court message par heure.",
    ),
    ("Check for updates", "Rechercher des mises à jour"),
    (
        "Ask GitHub once a day whether a newer seedpipe is out, and say so here and on the TV. Nothing is downloaded or installed.",
        "Vérifier chaque jour sur GitHub si une nouvelle version de seedpipe est disponible et le signaler ici et sur le téléviseur. Aucun téléchargement ni aucune installation.",
    ),
    (
        "Persistence is off, so these settings cannot be saved. Use launch options instead.",
        "La persistance est désactivée. Ces paramètres ne peuvent pas être enregistrés. Utilisez les options de lancement.",
    ),
    (
        "Saved on this device. They apply when the engine restarts; restarting stops playback for a few seconds.",
        "Enregistrés sur cet appareil. Ces paramètres s’appliqueront au redémarrage du moteur, qui interrompt la lecture pendant quelques secondes.",
    ),
    (
        "Saved with the library. Launch options win over saved values. Restart seedpipe to apply.",
        "Enregistrés avec la bibliothèque. Les options de lancement ont priorité sur les valeurs enregistrées. Redémarrez seedpipe pour appliquer les changements.",
    ),
    ("The port was set by", "Le port a été défini par"),
    (
        "at launch: change it there, or use 0 for a free one, and restart seedpipe.",
        "au lancement. Modifiez cette option ou indiquez 0 pour choisir un port libre, puis redémarrez seedpipe.",
    ),
    (
        "Choose another port, or 0 for a free one, and restart.",
        "Choisissez un autre port ou indiquez 0 pour choisir un port libre, puis redémarrez.",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0) and the DHT. {}",
        "Impossible d’ouvrir le port BitTorrent {0} ({1}) ou tout autre port. Les pairs ne peuvent pas se connecter à seedpipe. Les connexions TCP sortantes restent possibles et seedpipe continue de rechercher des pairs via les trackers (en annonçant le port 0) et la DHT. {2t}",
    ),
    (
        "Not listening for peers: BitTorrent port {} could not be bound ({}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0). {}",
        "Impossible d’ouvrir le port BitTorrent {0} ({1}) ou tout autre port. Les pairs ne peuvent pas se connecter à seedpipe. Les connexions TCP sortantes restent possibles et seedpipe continue de rechercher des pairs via les trackers (en annonçant le port 0). {2t}",
    ),
    (
        "BitTorrent port {} could not be bound ({}), so seedpipe listens on port {} until it restarts. Peers can still connect in, but a router forward or firewall rule for port {} does not reach it. {}",
        "Impossible d’ouvrir le port BitTorrent {0} ({1}). seedpipe écoute donc sur le port {2} jusqu’au prochain redémarrage. Les pairs peuvent toujours se connecter, mais les redirections du routeur et les règles de pare-feu pour le port {3} ne s’appliquent pas au port utilisé. {4t}",
    ),
    (
        "Save for next start",
        "Enregistrer pour le prochain démarrage",
    ),
    ("Save and restart", "Enregistrer et redémarrer"),
    (
        "Saved. Restarting the engine; this page reloads in a few seconds.",
        "Paramètres enregistrés. Le moteur redémarre. Cette page s’actualisera dans quelques secondes.",
    ),
    (
        "Saved. A restart is already under way; restart again in a few seconds to apply this change.",
        "Paramètres enregistrés. Un redémarrage est déjà en cours. Relancez le redémarrage dans quelques secondes pour appliquer ce changement.",
    ),
    (
        "Saved. Restart the engine to apply.",
        "Paramètres enregistrés. Redémarrez le moteur pour les appliquer.",
    ),
    (
        "Saved. Restart seedpipe to apply.",
        "Paramètres enregistrés. Redémarrez seedpipe pour les appliquer.",
    ),
    (
        "{} must be a whole number.",
        "La valeur de « {0t} » doit être un nombre entier.",
    ),
    (
        "BitTorrent port (0 to 65535)",
        "Port BitTorrent (de 0 à 65535)",
    ),
];
