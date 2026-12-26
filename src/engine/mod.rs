//! Moteur de téléchargement multi-connexions, sans UI.
//!
//! Le fichier est découpé en morceaux (`Segment`) téléchargés en parallèle par N connexions.
//! Une connexion qui finit tôt prend la moitié du plus gros morceau restant (vol de travail) :
//! aucune connexion ne reste à rien faire tant qu'il reste au moins 2 × `min_chunk`.
//! Reprise : fichier `.part` à sa taille finale + état `.part.json` (morceaux faits) écrit de
//! façon atomique toutes les 500 ms, après `sync_data` du `.part` : un `kill -9` ou une coupure
//! de courant ne fait perdre que la dernière demi-seconde.
//! Le `.part` est creux (Windows : `FSCTL_SET_SPARSE` ; Linux : `set_len` l'est déjà) : sans ça,
//! NTFS remplit de zéros, dans l'appel d'écriture même, tout ce qui précède une écriture loin
//! dans le fichier (des Go), ce qui bloquait les connexions, la pause et l'annulation.

mod limite;
mod probe;
pub use limite::Seau;
pub use probe::{name_from_disposition, name_from_url, probe, sanitize};

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const MAX_CONNECTIONS: usize = 32;
/// Taille d'une lecture réseau ; un vol laisse toujours au moins ça au volé (voir `claim`).
const BUF: usize = 64 * 1024;
const SAVE_EVERY: Duration = Duration::from_millis(500);
/// Pause ou annulation : attente maximale des connexions avant de rendre la main ; une connexion
/// bloquée (serveur muet) finit seule ensuite, sans plus rien écrire.
const STOP_GRACE: Duration = Duration::from_millis(300);
/// Lecture réseau sans rien recevoir : au-delà, la connexion réessaie. Court aussi pour qu'une
/// connexion détachée après une pause ne garde pas longtemps son socket et le `.part` ouverts.
const LECTURE_MAX: Duration = Duration::from_secs(10);
/// Échecs au total pour une connexion, progrès compris : une boucle de réponses courtes (serveur
/// qui coupe toujours) finit par s'arrêter.
const MAX_ECHECS: u32 = 200;
/// Redirections suivies au plus (à la main : le cookie ne suit que sur le même hôte).
const MAX_REDIRECTIONS: usize = 8;
/// Mesure du gain (statistiques) : la 1re connexion travaille seule `SOLO` après son premier
/// octet, débit lu entre `SOLO_DEBUT` et `SOLO` (après la poignée de main et le gros du démarrage
/// lent de TCP), puis les autres s'ouvrent ; sans premier octet après `SOLO_MAX`, elles partent
/// quand même (rien de mesuré).
const SOLO_DEBUT: Duration = Duration::from_millis(300);
const SOLO: Duration = Duration::from_millis(1000);
const SOLO_MAX: Duration = Duration::from_secs(2);
/// Reste à télécharger en dessous duquel rien n'est mesuré (pas de phase seule).
pub const MESURE_MIN: u64 = 8_000_000;

#[derive(Clone, Debug)]
pub struct Options {
    /// Connexions simultanées (1 à 32).
    pub connections: usize,
    /// Plus petit morceau qu'on découpe ou qu'on vole.
    pub min_chunk: u64,
    /// Empreinte attendue (hex), vérifiée à la fin.
    pub expected_sha256: Option<String>,
    /// Échecs de suite sans progrès avant qu'une connexion abandonne.
    pub max_retries: u32,
    /// En-têtes ajoutés à chaque requête (Referer, Cookie venus de l'extension).
    pub headers: Vec<(String, String)>,
    /// Plus grande plage demandée en une requête (0 = tout le morceau) : la connexion enchaîne
    /// les requêtes (CDN vidéo qui refuse ou bride les grosses plages, comme googlevideo).
    pub max_request: u64,
    /// Plages exigées : un serveur qui les refuse donne `ERR_PLAGES` au lieu du repli sur une
    /// connexion (les vidéos repassent alors par yt-dlp).
    pub require_ranges: bool,
    /// Tri par type : dossier choisi d'après le nom donné par la sonde, seulement quand aucun
    /// nom n'est encore choisi (jamais à une reprise) ; le dossier retenu est dans `Live.dir`.
    pub tri: Option<Tri>,
    /// Phase seule de la 1re connexion pour mesurer le gain (voir `SOLO`) ; coupée par le
    /// comparatif, qui mesure lui-même.
    pub mesurer: bool,
}

/// Dossier d'un fichier d'après son nom (voir `Options::tri`).
#[derive(Clone)]
pub struct Tri(pub Arc<dyn Fn(&str) -> PathBuf + Send + Sync>);

impl std::fmt::Debug for Tri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tri")
    }
}

impl Default for Options {
    fn default() -> Self {
        Options {
            connections: 8,
            min_chunk: 1 << 20,
            expected_sha256: None,
            max_retries: 6,
            headers: Vec::new(),
            max_request: 0,
            require_ranges: false,
            tri: None,
            mesurer: true,
        }
    }
}

/// Ce que le serveur dit du fichier.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Probe {
    pub size: Option<u64>,
    pub ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub file_name: String,
    pub content_type: Option<String>,
    /// URL finale après redirections (les connexions y vont directement).
    pub url: String,
}

/// Morceau `[start, end)` dont `[start, pos)` est écrit sur le disque.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Segment {
    pub start: u64,
    pub pos: u64,
    pub end: u64,
    /// Connexion qui le télécharge.
    #[serde(skip)]
    pub worker: Option<usize>,
    /// Né d'un vol (« fini tôt ? prends la moitié »).
    #[serde(skip)]
    pub stolen: bool,
}

impl Segment {
    pub fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.pos)
    }
}

#[derive(Clone, Debug, Default)]
pub struct WorkerStat {
    /// Octets reçus par cette connexion pendant la session.
    pub bytes: u64,
    pub segment: Option<usize>,
    pub retries: u32,
    /// Dernière raison d'échec (« HTTP 429 », « timeout »…), pour le panneau de détail.
    pub error: Option<String>,
    /// Retirée : l'hôte refuse les connexions en plus (403/429/page/plage ignorée).
    pub dropped: bool,
    /// En attente d'un nouvel essai après une erreur (jusqu'aux premiers octets reçus).
    pub attente: bool,
}

/// État en direct, lu par l'UI (`Control::snapshot`).
#[derive(Clone, Debug, Default)]
pub struct Live {
    pub file_name: Option<String>,
    /// Dossier choisi par le tri par type (`Options::tri`), sinon `None` (celui donné).
    pub dir: Option<PathBuf>,
    pub size: Option<u64>,
    /// Téléchargement découpé (plages acceptées et taille connue).
    pub ranges: bool,
    pub segments: Vec<Segment>,
    pub workers: Vec<WorkerStat>,
    pub steals: u32,
    /// Octets reçus pendant cette session (hors reprise).
    pub received: u64,
    /// Le fichier distant a changé depuis la dernière fois : repris de zéro.
    pub restarted: bool,
    pub verifying: bool,
    /// Taille fixée par la fin du flux (pas de longueur annoncée) : une coupure ne se voit pas.
    pub size_unverified: bool,
    /// Torrents : pairs connectés, octets envoyés, partage en cours après la fin.
    pub peers: u32,
    pub uploaded: u64,
    /// Débit d'envoi (octets/s).
    pub up_speed: f64,
    pub seeding: bool,
    /// Torrents : carte des pièces réduite (0 = rien, 255 = tout reçu) ; vide sinon.
    pub pieces: Vec<u8>,
    /// Vidéo finie mais passe finale de yt-dlp ratée (sous-titres, miniature, chapitres) :
    /// message brut, affiché comme avertissement.
    pub avis: Option<String>,
    /// Posée à la fin d'un téléchargement réussi par le moteur (sinon `None`).
    pub mesure: Option<Mesure>,
}

/// Gain d'une session sur une seule connexion : durée réelle (sonde comprise) et durée estimée
/// sur une seule connexion (≥ réelle), en secondes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mesure {
    pub reel: f64,
    /// `None` : une limite de débit a joué (rien de comparable). Une connexion seule, ou rien de
    /// mesurable (petit reste, 1re connexion en échec) : durée réelle (1×, prudent).
    pub seul: Option<f64>,
}

impl Mesure {
    /// Somme de deux sessions (parties d'une vidéo).
    pub fn plus(self, m: Mesure) -> Mesure {
        Mesure {
            reel: self.reel + m.reel,
            seul: self.seul.zip(m.seul).map(|(a, b)| a + b),
        }
    }
}

impl Live {
    /// Octets écrits sur le disque (reprise comprise).
    pub fn done(&self) -> u64 {
        self.segments.iter().map(|s| s.pos - s.start).sum()
    }

    /// Toutes les connexions encore au travail attendent un nouvel essai (coupure réseau,
    /// serveur qui ne répond plus) : « Reconnexion… ».
    pub fn reconnexion(&self) -> bool {
        let mut actives = self
            .workers
            .iter()
            .filter(|w| !w.dropped && w.segment.is_some())
            .peekable();
        actives.peek().is_some() && actives.all(|w| w.attente)
    }
}

/// Lien entre un téléchargement et ceux qui le suivent ou l'arrêtent.
#[derive(Default)]
pub struct Control {
    pub stop: AtomicBool,
    live: Mutex<Live>,
    /// Limites de débit appliquées à chaque lecture (globale partagée, propre au téléchargement),
    /// réglables en direct.
    pub limites: Vec<Arc<Seau>>,
}

impl Control {
    pub fn with_live(live: Live) -> Self {
        Control {
            stop: AtomicBool::new(false),
            live: Mutex::new(live),
            limites: Vec::new(),
        }
    }
    pub fn avec_limites(limites: Vec<Arc<Seau>>) -> Self {
        Control {
            limites,
            ..Default::default()
        }
    }
    pub fn snapshot(&self) -> Live {
        self.lock().clone()
    }
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    /// État en direct à modifier (yt-dlp et torrents remplissent le même `Live`).
    pub fn lock(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done(PathBuf),
    /// Arrêt demandé : l'état est sauvegardé, `run` reprendra où il s'est arrêté.
    Stopped,
}

/// Fichier d'état à côté du `.part`.
#[derive(Serialize, Deserialize)]
struct Saved {
    url: String,
    size: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    segments: Vec<Segment>,
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(LECTURE_MAX)
        .redirects(0)
        .user_agent(&format!(
            "{}/{}",
            crate::APP_NAME,
            env!("CARGO_PKG_VERSION")
        ))
        .build()
}

pub fn part_path(target: &Path) -> PathBuf {
    with_suffix(target, ".part")
}

pub fn state_path(target: &Path) -> PathBuf {
    with_suffix(target, ".part.json")
}

fn with_suffix(p: &Path, s: &str) -> PathBuf {
    let mut o = p.as_os_str().to_owned();
    o.push(s);
    PathBuf::from(o)
}

/// Erreur de `run` quand le lien mène à une page web (l'UI propose alors yt-dlp).
pub const ERR_PAGE: &str = "This link is a web page, not a file.";
/// Erreur de `run` : pas assez de place sur le disque pour ce qui reste à télécharger.
pub const ERR_ESPACE: &str = "Not enough free disk space for this file.";
/// Erreur de `run` : le lien a marché puis l'hôte refuse tout (lien signé expiré, session finie).
pub const ERR_EXPIRE: &str = "The link has expired or is no longer allowed.";
/// Erreur de `run` : le serveur envoie le fichier compressé (Content-Encoding) malgré la demande.
pub const ERR_ENCODAGE: &str = "The server sends the file compressed; it cannot be saved as is.";
/// Erreur de `run` (Windows) : FAT32 ne garde pas de fichier de 4 Gio ou plus.
pub const ERR_FAT32: &str = "This drive (FAT32) cannot hold files of 4 GB or more.";
/// Erreur de `run` avec `require_ranges` : le serveur ne découpe pas (pas de 206).
pub const ERR_PLAGES: &str = "The server refuses ranges.";

/// Requête GET avec redirections suivies à la main : le cookie (venu de l'extension) n'est
/// renvoyé qu'au même hôte que `origine`, le Referer réduit à son origine vers un autre hôte.
/// Renvoie la réponse et l'URL finale ; une réponse 3xx = trop de redirections.
// Même type d'erreur que `ureq::Request::call`, gardé tel quel pour `classify`.
#[allow(clippy::result_large_err)]
fn requete(
    agent: &ureq::Agent,
    origine: &str,
    url: &str,
    headers: &[(String, String)],
    range: Option<&str>,
) -> Result<(ureq::Response, String), ureq::Error> {
    let mut url = url.to_string();
    let mut sauts = 0;
    loop {
        let mut req = agent.get(&url).set("Accept-Encoding", "identity");
        for (k, v) in entetes_pour(headers, origine, &url) {
            req = req.set(k, &v);
        }
        if let Some(r) = range {
            req = req.set("Range", r);
        }
        let resp = req.call()?;
        let suite = resp
            .header("Location")
            .filter(|_| matches!(resp.status(), 301 | 302 | 303 | 307 | 308));
        match suite {
            Some(l) if sauts < MAX_REDIRECTIONS => {
                url = joindre(&url, l.trim());
                sauts += 1;
            }
            // Trop de redirections : le 3xx est rendu tel quel.
            _ => return Ok((resp, url)),
        }
    }
}

/// En-têtes à envoyer à `url` : Cookie seulement au même hôte que `origine`, Referer réduit à
/// son origine (`https://hôte/`) si `url` est sur un autre hôte que lui.
fn entetes_pour<'a>(
    headers: &'a [(String, String)],
    origine: &str,
    url: &str,
) -> Vec<(&'a str, String)> {
    let h = hote(url);
    headers
        .iter()
        .filter_map(|(k, v)| {
            if k.eq_ignore_ascii_case("cookie") {
                (h == hote(origine)).then(|| (k.as_str(), v.clone()))
            } else if k.eq_ignore_ascii_case("referer") && hote(v) != h {
                let schema = v.split_once("://").map_or("https", |(s, _)| s);
                Some((k.as_str(), format!("{schema}://{}/", hote(v))))
            } else {
                Some((k.as_str(), v.clone()))
            }
        })
        .collect()
}

/// Hôte (et port) d'une URL, en minuscules, sans identifiants.
fn hote(url: &str) -> String {
    let r = url.split_once("://").map_or(url, |(_, r)| r);
    let a = r.split(['/', '?', '#']).next().unwrap_or("");
    a.rsplit('@').next().unwrap_or(a).to_ascii_lowercase()
}

/// `Location` relatif à `base` → URL absolue.
fn joindre(base: &str, loc: &str) -> String {
    if loc.contains("://") {
        return loc.to_string();
    }
    let (schema, reste) = base.split_once("://").unwrap_or(("http", base));
    if let Some(l) = loc.strip_prefix("//") {
        return format!("{schema}://{l}");
    }
    let fin_hote = reste.find(['/', '?', '#']).unwrap_or(reste.len());
    let racine = format!("{schema}://{}", &reste[..fin_hote]);
    if loc.starts_with('/') {
        return format!("{racine}{loc}");
    }
    let chemin = reste[fin_hote..].split(['?', '#']).next().unwrap_or("");
    let dossier = chemin.rsplit_once('/').map_or("", |(d, _)| d);
    format!("{racine}{dossier}/{loc}")
}

/// Réponse compressée (Content-Encoding autre que `identity`) : ses octets ne sont pas le fichier.
fn encode(r: &ureq::Response) -> bool {
    r.header("Content-Encoding")
        .is_some_and(|e| !e.trim().is_empty() && !e.trim().eq_ignore_ascii_case("identity"))
}

/// Raison courte d'une erreur ureq, sans l'URL (jeton d'un lien signé).
fn raison(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Status(c, _) => format!("HTTP {c}"),
        ureq::Error::Transport(t) if t.to_string().contains("timed out") => "timeout".into(),
        ureq::Error::Transport(t) => t.kind().to_string(),
    }
}

/// ETag égaux, faibles (`W/`) ou non.
fn etag_eq(a: &str, b: &str) -> bool {
    let f = |s: &str| s.trim().trim_start_matches("W/").to_string();
    f(a) == f(b)
}

/// Télécharge `url` dans `dir`. `name` : nom déjà choisi (reprise) ; sinon celui du serveur,
/// rendu unique (« nom (1).ext »). Bloquant : à lancer dans un fil.
pub fn run(
    url: &str,
    dir: &Path,
    name: Option<&str>,
    opts: &Options,
    ctl: &Arc<Control>,
) -> Result<Outcome, String> {
    let debut = Instant::now();
    let agent = agent();
    // Sonde dans un fil détaché : une pause ou une annulation pendant la connexion (serveur muet)
    // rend la main tout de suite ; le fil finit seul à son délai.
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let (agent, url, headers) = (agent.clone(), url.to_string(), opts.headers.clone());
        std::thread::spawn(move || {
            let _ = tx.send(probe(&agent, &url, &headers));
        });
    }
    let p = loop {
        if ctl.stop.load(Ordering::Relaxed) {
            return Ok(Outcome::Stopped);
        }
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(r) => break r?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err("probe: failed".into()),
        }
    };
    if est_page(&p, url) {
        return Err(ERR_PAGE.into());
    }
    if opts.require_ranges && !(p.ranges && p.size.is_some()) {
        return Err(ERR_PLAGES.into());
    }
    let trie = match (&opts.tri, name) {
        (Some(t), None) => Some((t.0)(&p.file_name)),
        _ => None,
    };
    let dir = trie.as_deref().unwrap_or(dir);
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = match name {
        Some(n) => n.to_string(),
        None => reserve_name(dir, &p.file_name)?,
    };
    let target = dir.join(&name);
    {
        let mut l = ctl.lock();
        l.file_name = Some(name);
        l.dir = trie.clone();
    }
    let (o, solo) = match attempt(&agent, url, &p, &target, opts, ctl, false)? {
        Step::Fallback if opts.require_ranges => return Err(ERR_PLAGES.into()),
        // Un serveur a répondu 200 à une plage : tout reprendre sur une seule connexion.
        Step::Fallback => match attempt(&agent, url, &p, &target, opts, ctl, true)? {
            Step::Fallback => return Err("server ignores ranges".into()),
            Step::Done(o, s) => (o, s),
        },
        Step::Done(o, s) => (o, s),
    };
    if matches!(o, Outcome::Done(_)) {
        let reel = debut.elapsed().as_secs_f64();
        let mut l = ctl.lock();
        let seul = match (solo.debit, solo.premier) {
            _ if solo.bride => None,
            // Avant le 1er octet (sonde, connexion) pareil, puis tout au débit d'une seule.
            (Some(d), Some(t)) if solo.n > 1 && d > 0.0 => {
                Some(reel.max(t.duration_since(debut).as_secs_f64() + l.received as f64 / d))
            }
            _ => Some(reel),
        };
        l.mesure = Some(Mesure { reel, seul });
    }
    Ok(o)
}

/// Réponse HTML à un lien qui ne finit pas par .htm(l) : une page (vidéo, partage…), pas un
/// fichier.
pub fn est_page(p: &Probe, url: &str) -> bool {
    let chemin = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    est_html(p.content_type.as_deref()) && !chemin.ends_with(".html") && !chemin.ends_with(".htm")
}

/// Type de contenu HTML (`text/html`, `application/xhtml+xml`).
fn est_html(c: Option<&str>) -> bool {
    c.is_some_and(|c| {
        let c = c.trim_start().to_ascii_lowercase();
        c.starts_with("text/html") || c.starts_with("application/xhtml+xml")
    })
}

enum Step {
    Done(Outcome, Solo),
    Fallback,
}

/// Phase seule d'une tentative : connexions, débit de la 1re connexion seule (octets/s),
/// instant de son 1er octet, limite de débit vue en route.
#[derive(Default)]
struct Solo {
    n: usize,
    debit: Option<f64>,
    premier: Option<Instant>,
    bride: bool,
}

/// Données partagées par les connexions d'une tentative (fils détachés : une connexion bloquée
/// ne retient pas la pause).
struct Shared {
    agent: ureq::Agent,
    /// URL donnée (portée du cookie) et URL finale après redirections (celle qu'on demande).
    origine: String,
    url: String,
    file: File,
    probe: Probe,
    opts: Options,
    ctl: Arc<Control>,
    ranged: bool,
    /// Arrêt de toutes les connexions (erreur fatale ou repli).
    abort: AtomicBool,
    fallback: AtomicBool,
    error: Mutex<Option<String>>,
    /// Connexions encore en vie.
    actifs: AtomicUsize,
    /// Les connexions autres que la 1re peuvent partir (fin de la phase seule).
    ouvert: AtomicBool,
}

impl Shared {
    fn halted(&self) -> bool {
        self.ctl.stop.load(Ordering::Relaxed) || self.abort.load(Ordering::Relaxed)
    }
    fn set_error(&self, e: String) {
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
    }
    /// Se retirer s'il reste une autre connexion (jamais la dernière, même à plusieurs à la fois).
    fn retirer(&self) -> bool {
        self.actifs
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |a| {
                (a > 1).then(|| a - 1)
            })
            .is_ok()
    }
}

fn attempt(
    agent: &ureq::Agent,
    url: &str,
    p: &Probe,
    target: &Path,
    opts: &Options,
    ctl: &Arc<Control>,
    force_single: bool,
) -> Result<Step, String> {
    let part = part_path(target);
    let side = state_path(target);
    let ranged = p.ranges && p.size.is_some() && !force_single;
    let mut restarted = false;
    let mut segments = None;
    if ranged {
        if let Some(s) = load(&side) {
            let len = fs::metadata(&part).map(|m| m.len()).ok();
            // ETag faible (`W/`) ou non : même fichier.
            let meme = match (&s.etag, &p.etag) {
                (Some(a), Some(b)) => etag_eq(a, b),
                (a, b) => a == b,
            };
            if s.size == p.size
                && meme
                && s.last_modified == p.last_modified
                && p.size.is_some_and(|t| {
                    // Écriture dans l'ordre (sans préallocation) : le .part peut être plus court,
                    // tant que tout ce qui est écrit y est.
                    len.is_some_and(|l| l == t || (l < t && s.segments.iter().all(|g| g.pos <= l)))
                        && coherents(&s.segments, t)
                })
            {
                segments = Some(s.segments);
            } else {
                restarted = true;
            }
        }
    } else {
        // Pas de reprise possible sans plages : un ancien état ne sert plus.
        let _ = fs::remove_file(&side);
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(segments.is_none())
        .open(&part)
        .map_err(|e| format!("{}: {e}", part.display()))?;
    if let Some(n) = p.size {
        let deja: u64 = segments.iter().flatten().map(|s| s.pos - s.start).sum();
        if espace_libre(target.parent().unwrap_or(Path::new(".")))
            .is_some_and(|l| l < n.saturating_sub(deja))
        {
            return Err(ERR_ESPACE.into());
        }
    }
    // Volume sans fichiers creux (exFAT, FAT32) : un gros fichier s'écrit dans l'ordre, sur une
    // connexion et sans préallocation, sinon chaque écriture loin dans le fichier remplit de
    // zéros tout ce qui la précède.
    // raccourci : une seule connexion sur ces volumes ; écrire en avançant avec vol borné si demandé.
    let sequentiel = match p.size {
        Some(t) => !selon_fs(nom_fs(&file).as_deref(), t)? && t > SEQUENTIEL_DES,
        None => false,
    };
    // Creux avant `set_len` : la taille finale n'occupe pas le disque, rien n'est rempli de zéros.
    rendre_creux(&file);
    if segments.is_none() && !sequentiel {
        if let Some(n) = p.size {
            file.set_len(n).map_err(|e| format!("preallocate: {e}"))?;
        }
    }
    let n = if ranged && !sequentiel {
        opts.connections.clamp(1, MAX_CONNECTIONS)
    } else {
        1
    };
    let bride = |ctl: &Control| ctl.limites.iter().any(|s| s.debit() > 0);
    let mut solo = Solo {
        n,
        bride: bride(ctl),
        ..Default::default()
    };
    let segments = segments.unwrap_or_else(|| match (ranged, p.size) {
        (true, Some(size)) => split(size, n, opts.min_chunk),
        _ => vec![Segment {
            end: p.size.unwrap_or(u64::MAX),
            ..Default::default()
        }],
    });
    {
        let mut l = ctl.lock();
        l.size = p.size;
        l.ranges = ranged;
        l.segments = segments;
        l.workers = vec![WorkerStat::default(); n];
        l.steals = 0;
        l.received = 0;
        l.restarted |= restarted;
        l.verifying = false;
        l.size_unverified = false;
    }
    let sh = Arc::new(Shared {
        agent: agent.clone(),
        origine: url.to_string(),
        url: if p.url.is_empty() { url } else { &p.url }.to_string(),
        file,
        probe: p.clone(),
        opts: opts.clone(),
        ctl: ctl.clone(),
        ranged,
        abort: AtomicBool::new(false),
        fallback: AtomicBool::new(false),
        error: Mutex::new(None),
        actifs: AtomicUsize::new(n),
        ouvert: AtomicBool::new(true),
    });
    // Phase seule seulement si elle peut mesurer quelque chose (plusieurs connexions, assez à
    // télécharger, pas de limite de débit).
    let reste: u64 = ctl.lock().segments.iter().map(Segment::remaining).sum();
    if opts.mesurer && n > 1 && reste >= MESURE_MIN && !solo.bride {
        sh.ouvert.store(false, Ordering::Relaxed);
    }
    let ouverture = Instant::now();
    let mut fenetre: Option<(Instant, u64)> = None;
    let fils: Vec<_> = (0..n)
        .map(|w| {
            let sh = sh.clone();
            std::thread::spawn(move || {
                if !worker(&sh, w) {
                    sh.actifs.fetch_sub(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    let mut dernier = Instant::now();
    let mut arret = None;
    while !fils.iter().all(|f| f.is_finished()) {
        std::thread::sleep(Duration::from_millis(20));
        // Pause / annulation : rendre la main vite, même si une connexion attend un serveur muet.
        if ctl.stop.load(Ordering::Relaxed)
            && arret.get_or_insert_with(Instant::now).elapsed() >= STOP_GRACE
        {
            break;
        }
        if ranged && dernier.elapsed() >= SAVE_EVERY {
            save(&sh, &side);
            dernier = Instant::now();
        }
        solo.bride |= bride(ctl);
        if !sh.ouvert.load(Ordering::Relaxed) {
            let (octets, finie) = {
                let l = ctl.lock();
                let w = &l.workers[0];
                (w.bytes, w.dropped || w.attente || fils[0].is_finished())
            };
            let maintenant = Instant::now();
            if octets > 0 && solo.premier.is_none() {
                solo.premier = Some(maintenant);
            }
            let seule = solo.premier.map(|t| maintenant - t);
            if fenetre.is_none() && seule.is_some_and(|d| d >= SOLO_DEBUT) {
                fenetre = Some((maintenant, octets));
            }
            let fin = seule.is_some_and(|d| d >= SOLO);
            if let (true, Some((t, b))) = (fin, fenetre) {
                solo.debit = Some((octets - b) as f64 / (maintenant - t).as_secs_f64());
            }
            // Fin de la mesure, 1re connexion en échec ou finie, muette, limite apparue.
            if fin
                || finie
                || solo.bride
                || solo.premier.is_none() && ouverture.elapsed() >= SOLO_MAX
            {
                sh.ouvert.store(true, Ordering::Relaxed);
            }
        }
    }
    if sh.fallback.load(Ordering::Relaxed) && !ctl.stop.load(Ordering::Relaxed) {
        return Ok(Step::Fallback);
    }
    let complete = ctl.lock().segments.iter().all(|s| s.remaining() == 0);
    if !complete {
        if ranged {
            save(&sh, &side);
        }
        let err = sh.error.lock().unwrap_or_else(|e| e.into_inner()).take();
        return match err {
            Some(e) => Err(e),
            None if ctl.stop.load(Ordering::Relaxed) => {
                Ok(Step::Done(Outcome::Stopped, Solo::default()))
            }
            None => Err("incomplete download".into()),
        };
    }
    // Toutes les connexions ont fini (pas d'arrêt) : plus personne n'écrit.
    let len = sh.file.metadata().map(|m| m.len()).ok();
    if let Some(t) = ctl.lock().size {
        debug_assert_eq!(len, Some(t), "longueur du .part");
        if len != Some(t) {
            return Err(format!("file length {} instead of {t}", len.unwrap_or(0)));
        }
    }
    sh.file.sync_all().map_err(|e| format!("sync: {e}"))?;
    drop(sh);
    if let Some(attendu) = &opts.expected_sha256 {
        ctl.lock().verifying = true;
        let h = sha256_file(&part).map_err(|e| format!("sha256: {e}"))?;
        ctl.lock().verifying = false;
        if !h.eq_ignore_ascii_case(attendu.trim()) {
            // Recommencer de zéro au prochain essai : l'état ne sert plus.
            let _ = fs::remove_file(&side);
            return Err(format!("sha256 mismatch: got {h}"));
        }
    }
    let fini = renommer_libre(&part, target)?;
    let _ = fs::remove_file(&side);
    if fini != target {
        ctl.lock().file_name = fini.file_name().map(|n| n.to_string_lossy().into_owned());
    }
    Ok(Step::Done(Outcome::Done(fini), solo))
}

/// Découpage initial en `n` morceaux d'au moins `min_chunk` (sauf fichier plus petit).
pub fn split(size: u64, n: usize, min_chunk: u64) -> Vec<Segment> {
    let parts = (size / min_chunk.max(1)).clamp(1, n.max(1) as u64);
    (0..parts)
        .map(|i| {
            let a = size * i / parts;
            Segment {
                start: a,
                pos: a,
                end: size * (i + 1) / parts,
                ..Default::default()
            }
        })
        .collect()
}

/// Morceau suivant pour la connexion `w` : un morceau libre, sinon la moitié haute du plus gros
/// morceau en cours. Invariant : le volé garde au moins `BUF` octets, donc l'écriture qu'il a
/// peut-être en vol (≤ `BUF`, bornée par l'ancienne fin) ne déborde jamais sur la part volée.
fn claim(sh: &Shared, w: usize) -> Option<usize> {
    let mut l = sh.ctl.lock();
    let i = match l
        .segments
        .iter()
        .position(|s| s.worker.is_none() && s.remaining() > 0)
    {
        Some(i) => i,
        None if sh.ranged => {
            let (i, s) = l
                .segments
                .iter()
                .enumerate()
                .filter(|(_, s)| s.worker.is_some())
                .max_by_key(|(_, s)| s.remaining())?;
            let reste = s.remaining();
            if reste < 2 * sh.opts.min_chunk.max(BUF as u64) {
                return None;
            }
            let mid = s.pos + reste / 2;
            let end = s.end;
            l.segments[i].end = mid;
            l.segments.push(Segment {
                start: mid,
                pos: mid,
                end,
                worker: None,
                stolen: true,
            });
            l.steals += 1;
            l.segments.len() - 1
        }
        None => return None,
    };
    l.segments[i].worker = Some(w);
    l.workers[w].segment = Some(i);
    Some(i)
}

enum FetchErr {
    Retry(String),
    Fatal(String),
    Fallback,
    /// L'hôte limite les connexions (403/429/503, page HTML, plage ignorée ou fausse) : raison,
    /// et ce que vaut l'erreur pour la dernière connexion en vie.
    Limit(String, Box<FetchErr>),
}

/// Échecs « hôte qui limite » de suite avant qu'une connexion en trop se retire.
const LIMIT_DROP: u32 = 2;

/// Vrai si la connexion s'est retirée elle-même (déjà décomptée de `actifs`).
fn worker(sh: &Shared, w: usize) -> bool {
    // Phase seule : les autres connexions attendent la mesure de la 1re.
    while w > 0 && !sh.ouvert.load(Ordering::Relaxed) {
        if sh.halted() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut echecs = 0u32;
    let mut total = 0u32;
    let mut limites = 0u32;
    let mut courant = None;
    while !sh.halted() {
        let i = match courant {
            Some(i) => i,
            None => match claim(sh, w) {
                Some(i) => i,
                None => return false,
            },
        };
        courant = Some(i);
        let avant = sh.ctl.lock().segments[i].pos;
        let r = match fetch(sh, w, i) {
            Err(FetchErr::Limit(raison, seul)) => {
                limites += 1;
                if sh.actifs.load(Ordering::SeqCst) <= 1 {
                    // Dernière connexion : l'erreur compte pour de bon (page, 403, repli…), sauf
                    // un 200 après des 206 réussis : passager, on ne jette pas ce qui est fait.
                    match *seul {
                        FetchErr::Fallback if sh.ctl.lock().done() > 0 => {
                            Err(FetchErr::Retry(raison))
                        }
                        seul => Err(seul),
                    }
                } else if limites >= LIMIT_DROP && sh.retirer() {
                    // L'hôte refuse les connexions en plus : rendre le morceau aux autres.
                    let mut l = sh.ctl.lock();
                    l.segments[i].worker = None;
                    l.workers[w].segment = None;
                    l.workers[w].retries += 1;
                    l.workers[w].error = Some(raison);
                    l.workers[w].dropped = true;
                    return true;
                } else {
                    Err(FetchErr::Retry(raison))
                }
            }
            r => r,
        };
        match r {
            Ok(()) => {
                // Réponse plus courte que demandé : continuer le même morceau.
                if sh.ctl.lock().segments[i].remaining() == 0 {
                    courant = None;
                }
                echecs = 0;
                limites = 0;
            }
            Err(FetchErr::Fallback) => {
                sh.fallback.store(true, Ordering::Relaxed);
                sh.abort.store(true, Ordering::Relaxed);
            }
            Err(FetchErr::Fatal(e)) => {
                if e == ERR_EXPIRE {
                    // Tout l'hôte refuse : les connexions retirées avant n'étaient pas « en trop ».
                    sh.ctl
                        .lock()
                        .workers
                        .iter_mut()
                        .for_each(|w| w.dropped = false);
                }
                sh.set_error(e);
                sh.abort.store(true, Ordering::Relaxed);
            }
            Err(FetchErr::Retry(e)) | Err(FetchErr::Limit(e, _)) => {
                let progres = sh.ctl.lock().segments[i].pos > avant;
                echecs = if progres { 1 } else { echecs + 1 };
                total += 1;
                {
                    let mut l = sh.ctl.lock();
                    l.workers[w].retries += 1;
                    l.workers[w].error = Some(e.clone());
                    l.workers[w].attente = true;
                }
                if echecs > sh.opts.max_retries || total > MAX_ECHECS {
                    // Rendre le morceau : une autre connexion pourra le prendre.
                    let mut l = sh.ctl.lock();
                    l.segments[i].worker = None;
                    l.workers[w].segment = None;
                    drop(l);
                    sh.set_error(e);
                    return false;
                }
                // Attente exponentielle : 250 ms, 500 ms… 8 s au plus, interrompue par un arrêt.
                let fin = Instant::now() + Duration::from_millis(250 << (echecs - 1).min(5));
                while Instant::now() < fin && !sh.halted() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    false
}

fn classify(e: ureq::Error) -> FetchErr {
    match e {
        ureq::Error::Status(c, r) => {
            let m = format!("HTTP {c}");
            match c {
                // Hôte qui limite les connexions par IP ou par lien signé.
                401 | 403 | 429 | 503 | 509 => {
                    let seul = if c == 429 || c == 503 {
                        FetchErr::Retry(m.clone())
                    } else if est_html(r.header("Content-Type")) {
                        FetchErr::Fatal(ERR_PAGE.into())
                    } else {
                        // La sonde avait réussi : lien signé expiré ou accès retiré.
                        FetchErr::Fatal(ERR_EXPIRE.into())
                    };
                    FetchErr::Limit(m, Box::new(seul))
                }
                410 => FetchErr::Fatal(ERR_EXPIRE.into()),
                408 | 500.. => FetchErr::Retry(m),
                _ => FetchErr::Fatal(m),
            }
        }
        // Pas le message complet : il contient l'URL (jeton d'un lien signé).
        t => FetchErr::Retry(raison(&t)),
    }
}

/// Erreur de lecture du corps, courte (« timeout »).
fn io_raison(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timeout".into(),
        _ => e.to_string(),
    }
}

/// `bytes a-b/total` → (a, b, total) ; total `*` → None.
fn content_range(cr: &str) -> Option<(u64, u64, Option<u64>)> {
    let (plage, total) = cr.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (a, b) = plage.split_once('-')?;
    Some((
        a.trim().parse().ok()?,
        b.trim().parse().ok()?,
        total.trim().parse().ok(),
    ))
}

/// Télécharge le morceau `i` depuis sa position jusqu'à sa fin (qui peut reculer en cours de
/// route si on lui vole sa moitié haute).
fn fetch(sh: &Shared, w: usize, i: usize) -> Result<(), FetchErr> {
    let (mut pos, end) = {
        let mut l = sh.ctl.lock();
        let s = &mut l.segments[i];
        if !sh.ranged {
            // Sans plages, chaque essai repart du début.
            s.pos = s.start;
        }
        (s.pos, s.end)
    };
    if end != u64::MAX && pos >= end {
        return Ok(());
    }
    // Requête bornée (`max_request`) : la réponse finit avant le morceau, `worker` continue.
    let fin = match sh.opts.max_request {
        0 => end,
        m => end.min(pos.saturating_add(m)),
    };
    let plage = sh.ranged.then(|| format!("bytes={pos}-{}", fin - 1));
    let (resp, _) = requete(
        &sh.agent,
        &sh.origine,
        &sh.url,
        &sh.opts.headers,
        plage.as_deref(),
    )
    .map_err(classify)?;
    if (300..400).contains(&resp.status()) {
        return Err(FetchErr::Fatal("too many redirects".into()));
    }
    // Octets compressés : jamais écrits comme fichier. Une plage compressée = pas de plages
    // (repli sur une connexion), une réponse entière compressée = erreur claire.
    if encode(&resp) {
        return Err(if sh.ranged {
            FetchErr::Limit("Content-Encoding".into(), Box::new(FetchErr::Fallback))
        } else {
            FetchErr::Fatal(ERR_ENCODAGE.into())
        });
    }
    // Une page web à la place du fichier (session expirée, anti-robot…) : ne rien écrire.
    if est_html(resp.header("Content-Type")) && !est_html(sh.probe.content_type.as_deref()) {
        return Err(FetchErr::Limit(
            "HTML page".into(),
            Box::new(FetchErr::Fatal(ERR_PAGE.into())),
        ));
    }
    let change = || FetchErr::Fatal("remote file changed".into());
    // Fin (exclue) de ce que la réponse couvre : jamais lire ni écrire au-delà.
    let mut limite = end;
    if sh.ranged {
        if resp.status() != 206 {
            // 200 = fichier entier depuis 0 : ne rien écrire à notre position.
            return Err(FetchErr::Limit(
                format!("HTTP {} instead of 206", resp.status()),
                Box::new(FetchErr::Fallback),
            ));
        }
        let cr = resp.header("Content-Range").unwrap_or("");
        let Some((a, b, total)) = content_range(cr) else {
            let m = format!("bad Content-Range: {cr}");
            return Err(FetchErr::Limit(m.clone(), Box::new(FetchErr::Retry(m))));
        };
        if total != sh.probe.size {
            return Err(change());
        }
        if a != pos || b < a || b >= end {
            let m = format!("bad Content-Range: {cr}");
            return Err(FetchErr::Limit(m.clone(), Box::new(FetchErr::Retry(m))));
        }
        limite = b + 1;
    }
    // Une réponse entière est cohérente d'elle-même ; entre plages, un autre ETag (CDN à
    // plusieurs nœuds) avec la même date et le même total (vérifié plus haut) est le même fichier.
    if let (true, Some(a), Some(b)) = (sh.ranged, &sh.probe.etag, resp.header("ETag")) {
        let meme_date = sh.probe.last_modified.is_some()
            && sh.probe.last_modified.as_deref() == resp.header("Last-Modified");
        if !etag_eq(a, b) && !meme_date {
            // Rien ne prouve que c'est le même fichier : tout reprendre sur une connexion.
            return Err(FetchErr::Fallback);
        }
    }
    let mut r = resp.into_reader();
    let mut buf = vec![0u8; BUF];
    loop {
        if sh.halted() {
            return Ok(());
        }
        let n = match r.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(FetchErr::Retry(io_raison(&e))),
        };
        // Arrêt pendant la lecture : plus rien n'est écrit (l'état a peut-être déjà été sauvé).
        if sh.halted() {
            return Ok(());
        }
        let end = sh.ctl.lock().segments[i].end.min(limite);
        if n == 0 {
            if end == u64::MAX {
                // Taille inconnue : la fin du flux fixe la taille.
                let mut l = sh.ctl.lock();
                l.segments[i].end = pos;
                l.size = Some(pos);
                l.size_unverified = true;
                return Ok(());
            }
            return Err(FetchErr::Retry("connection closed early".into()));
        }
        let k = (n as u64).min(end.saturating_sub(pos)) as usize;
        // Jamais au-delà de la taille annoncée.
        if let Some(t) = sh.probe.size {
            debug_assert!(pos + k as u64 <= t, "écriture au-delà de la fin");
            if pos + k as u64 > t {
                return Err(FetchErr::Fatal("write beyond end of file".into()));
            }
        }
        write_at(&sh.file, &buf[..k], pos).map_err(|e| FetchErr::Fatal(format!("write: {e}")))?;
        pos += k as u64;
        let fini = {
            let mut l = sh.ctl.lock();
            l.segments[i].pos = pos;
            l.received += k as u64;
            l.workers[w].bytes += k as u64;
            l.workers[w].attente = false;
            pos >= l.segments[i].end || pos >= limite
        };
        // Limites de débit (globale, du téléchargement) : la plus longue attente, par petits
        // pas, interrompue par un arrêt ou un changement de limite. Fin du morceau : la dette
        // reste dans le seau, payée par les lectures suivantes.
        let limites = &sh.ctl.limites;
        let attente = limites.iter().filter_map(|s| s.prendre(k as u64)).max();
        if fini {
            return Ok(());
        }
        if let Some(d) = attente {
            let avant: Vec<u64> = limites.iter().map(|s| s.debit()).collect();
            let fin = Instant::now() + d;
            while Instant::now() < fin
                && !sh.halted()
                && limites.iter().map(|s| s.debit()).eq(avant.iter().copied())
            {
                std::thread::sleep((fin - Instant::now()).min(Duration::from_millis(50)));
            }
        }
    }
}

/// Morceaux repris cohérents : ils couvrent `[0, taille)` sans trou ni chevauchement, chaque
/// position dans ses bornes. Sinon l'état est faux : reprise de zéro.
fn coherents(segs: &[Segment], taille: u64) -> bool {
    let mut v: Vec<_> = segs.iter().collect();
    v.sort_by_key(|s| (s.start, s.end));
    let mut attendu = 0;
    for s in v {
        if s.start != attendu || s.pos < s.start || s.pos > s.end {
            return false;
        }
        attendu = s.end;
    }
    attendu == taille
}

/// Windows : `.part` creux. Sans ça, NTFS remplit de zéros dans l'appel d'écriture tout ce qui
/// précède une écriture loin dans le fichier. Échec (FAT/exFAT) ignoré.
/// raccourci : sur exFAT (clé USB) le remplissage reste ; écrire dans l'ordre si un jour demandé.
#[cfg(windows)]
fn rendre_creux(f: &File) {
    use std::os::windows::io::AsRawHandle;
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h: *mut std::ffi::c_void,
            code: u32,
            inb: *const std::ffi::c_void,
            insize: u32,
            outb: *mut std::ffi::c_void,
            outsize: u32,
            ret: *mut u32,
            ov: *mut std::ffi::c_void,
        ) -> i32;
    }
    let mut n = 0u32;
    // SAFETY : poignée valide pendant l'appel, aucun tampon (entrée nulle = rendre creux).
    unsafe {
        DeviceIoControl(
            f.as_raw_handle().cast(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut n,
            std::ptr::null_mut(),
        );
    }
}

/// Au-delà, un fichier sur un volume sans fichiers creux s'écrit dans l'ordre.
const SEQUENTIEL_DES: u64 = 64 << 20;

/// Le volume (nom du système de fichiers) garde-t-il un fichier creux de `taille` octets ?
/// Inconnu = oui (Linux, échec de la requête) ; FAT32 refuse 4 Gio et plus.
fn selon_fs(fs: Option<&str>, taille: u64) -> Result<bool, String> {
    let Some(fs) = fs.map(str::to_ascii_uppercase) else {
        return Ok(true);
    };
    if fs == "FAT32" && taille >= 1 << 32 {
        return Err(ERR_FAT32.into());
    }
    Ok(matches!(fs.as_str(), "NTFS" | "REFS"))
}

/// Windows : nom du système de fichiers du volume du fichier (« NTFS », « exFAT »…).
#[cfg(windows)]
fn nom_fs(f: &File) -> Option<String> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumeInformationByHandleW(
            h: *mut std::ffi::c_void,
            nom: *mut u16,
            nom_len: u32,
            serie: *mut u32,
            composant: *mut u32,
            drapeaux: *mut u32,
            fs: *mut u16,
            fs_len: u32,
        ) -> i32;
    }
    let mut fs = [0u16; 64];
    // SAFETY : poignée valide pendant l'appel, tampon de 64 caractères, sorties facultatives nulles.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle().cast(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    let n = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
    (ok != 0).then(|| String::from_utf16_lossy(&fs[..n]))
}

/// Linux : fichiers creux partout où on écrit (ext4, btrfs, xfs, tmpfs…).
#[cfg(not(windows))]
fn nom_fs(_: &File) -> Option<String> {
    None
}

/// Renomme le `.part` en `cible` sans jamais remplacer un fichier apparu entre-temps ; sinon
/// « nom (1).ext »… Renvoie le chemin final.
pub fn renommer_libre(part: &Path, cible: &Path) -> Result<PathBuf, String> {
    let dir = cible.parent().unwrap_or(Path::new("."));
    let nom = cible
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut c = cible.to_path_buf();
    loop {
        match renommer_sans_remplacer(part, &c) {
            Ok(()) => return Ok(c),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                c = dir.join(unique_name(dir, &nom));
            }
            Err(e) => return Err(format!("rename: {e}")),
        }
    }
}

/// Windows : `MoveFileExW` sans `MOVEFILE_REPLACE_EXISTING` (`fs::rename` remplace).
#[cfg(windows)]
fn renommer_sans_remplacer(de: &Path, vers: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(de: *const u16, vers: *const u16, drapeaux: u32) -> i32;
    }
    let w = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
    let (a, b) = (w(de), w(vers));
    // SAFETY : chaînes terminées par 0 ; 0 = pas de remplacement, même volume.
    if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), 0) } != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // ERROR_FILE_EXISTS (80) / ERROR_ALREADY_EXISTS (183)
    Err(match e.raw_os_error() {
        Some(80 | 183) => io::ErrorKind::AlreadyExists.into(),
        _ => e,
    })
}

/// Unix : lien dur (échoue si la cible existe) puis suppression du `.part` ; système de fichiers
/// sans liens durs → contrôle puis `rename` (petite fenêtre de course, acceptée).
#[cfg(not(windows))]
fn renommer_sans_remplacer(de: &Path, vers: &Path) -> io::Result<()> {
    match fs::hard_link(de, vers) {
        Ok(()) => fs::remove_file(de),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) if vers.exists() => Err(io::ErrorKind::AlreadyExists.into()),
        Err(_) => fs::rename(de, vers),
    }
}

/// Linux : `set_len` donne déjà un fichier creux.
#[cfg(not(windows))]
fn rendre_creux(_: &File) {}

/// Octets libres pour l'utilisateur sur le disque de `dir` (None = inconnu).
#[cfg(windows)]
pub fn espace_libre(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            libre: *mut u64,
            total: *mut u64,
            tout: *mut u64,
        ) -> i32;
    }
    let w: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut libre = 0u64;
    // SAFETY : chaîne terminée par 0, sorties facultatives nulles.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            w.as_ptr(),
            &mut libre,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(libre)
}

#[cfg(unix)]
pub fn espace_libre(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY : chaîne C valide, `statvfs` remplit la structure.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
}

#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

/// Instantané des morceaux, `sync_data` du `.part` (les octets annoncés sont sur le disque),
/// puis état écrit dans un fichier temporaire renommé (jamais d'état à moitié écrit).
fn save(sh: &Shared, side: &Path) {
    let segments = sh.ctl.lock().segments.clone();
    if sh.file.sync_data().is_err() {
        return;
    }
    let s = Saved {
        url: sh.origine.clone(),
        size: sh.probe.size,
        etag: sh.probe.etag.clone(),
        last_modified: sh.probe.last_modified.clone(),
        segments,
    };
    let Ok(json) = serde_json::to_vec(&s) else {
        return;
    };
    let _ = write_atomic(side, &json);
}

pub fn write_atomic(p: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = with_suffix(p, ".tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, p)
}

fn load(side: &Path) -> Option<Saved> {
    serde_json::from_slice(&fs::read(side).ok()?).ok()
}

/// Nom libre réservé en créant son `.part` (`create_new`) : deux téléchargements lancés en même
/// temps n'écrivent jamais dans le même fichier.
pub fn reserve_name(dir: &Path, name: &str) -> Result<String, String> {
    loop {
        let n = unique_name(dir, name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(part_path(&dir.join(&n)))
        {
            Ok(_) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
}

/// « nom.ext », sinon « nom (1).ext »… libre (ni fichier fini ni `.part`).
pub fn unique_name(dir: &Path, name: &str) -> String {
    let libre = |n: &str| !dir.join(n).exists() && !part_path(&dir.join(n)).exists();
    if libre(name) {
        return name.to_string();
    }
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) if !b.is_empty() => (b, format!(".{e}")),
        _ => (name, String::new()),
    };
    (1..)
        .map(|k| format!("{base} ({k}){ext}"))
        .find(|n| libre(n))
        .unwrap_or_default()
}

pub fn sha256_file(p: &Path) -> io::Result<String> {
    let mut f = File::open(p)?;
    let mut c = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        c.update(&buf[..n]);
    }
    Ok(hex(c.finish().as_ref()))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Comparatif : télécharge `url` avec `connections` connexions dans un dossier temporaire
/// pendant `max` au plus, puis efface tout. Renvoie le débit moyen en octets/s.
pub fn measure(
    url: &str,
    connections: usize,
    max: Duration,
    ctl: &Arc<Control>,
) -> Result<f64, String> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "{}-bench-{}-{}",
        crate::APP_NAME,
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let opts = Options {
        connections,
        mesurer: false,
        ..Default::default()
    };
    let debut = Instant::now();
    let r = std::thread::scope(|s| {
        let f = s.spawn(|| run(url, &dir, None, &opts, ctl));
        while !f.is_finished() {
            if debut.elapsed() >= max {
                ctl.request_stop();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        f.join().unwrap_or_else(|_| Err("panic".into()))
    });
    let duree = debut.elapsed().as_secs_f64();
    let _ = fs::remove_dir_all(&dir);
    r?;
    Ok(ctl.snapshot().received as f64 / duree.max(1e-3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoupage() {
        let s = split(10 << 20, 8, 1 << 20);
        assert_eq!(s.len(), 8);
        assert_eq!(s[0].start, 0);
        assert_eq!(s[7].end, 10 << 20);
        assert!(s.windows(2).all(|w| w[0].end == w[1].start));
        // Petit fichier : pas de morceau sous `min_chunk`.
        assert_eq!(split(3 << 20, 32, 1 << 20).len(), 3);
        assert_eq!(split(0, 8, 1 << 20).len(), 1);
    }

    #[test]
    fn page_web_ou_fichier() {
        let p = |c: &str| Probe {
            content_type: Some(c.into()),
            ..Default::default()
        };
        assert!(est_page(
            &p("text/html; charset=utf-8"),
            "https://www.youtube.com/watch?v=x"
        ));
        assert!(!est_page(&p("text/html"), "https://a.b/doc/page.html?x=1"));
        assert!(!est_page(&p("application/zip"), "https://a.b/f"));
        assert!(!est_page(&Probe::default(), "https://a.b/f"));
        assert!(est_html(Some("application/xhtml+xml")));
        assert!(est_html(Some(" Text/HTML; charset=UTF-8")));
        assert!(!est_html(Some("application/octet-stream")));
        assert!(!est_html(None));
    }

    #[test]
    fn volumes_sans_creux() {
        // Audit M12 : exFAT/FAT32 → écriture dans l'ordre ; FAT32 refuse 4 Gio et plus.
        assert_eq!(selon_fs(None, 1 << 40), Ok(true));
        assert_eq!(selon_fs(Some("NTFS"), 1 << 40), Ok(true));
        assert_eq!(selon_fs(Some("ReFS"), 1 << 40), Ok(true));
        assert_eq!(selon_fs(Some("exFAT"), 1 << 40), Ok(false));
        assert_eq!(selon_fs(Some("FAT32"), (1 << 32) - 1), Ok(false));
        assert_eq!(selon_fs(Some("FAT32"), 1 << 32), Err(ERR_FAT32.into()));
    }

    #[test]
    fn redirections_et_entetes() {
        assert_eq!(joindre("https://a.b/x/y?q", "/z"), "https://a.b/z");
        assert_eq!(joindre("https://a.b/x/y?q", "z.bin"), "https://a.b/x/z.bin");
        assert_eq!(joindre("https://a.b/x", "//c.d/e"), "https://c.d/e");
        assert_eq!(joindre("https://a.b/x", "http://c.d/e"), "http://c.d/e");
        assert_eq!(hote("https://u:p@A.b:8080/x?y"), "a.b:8080");
        let h = vec![
            ("Cookie".to_string(), "s=1".to_string()),
            ("Referer".to_string(), "https://a.b/page?t=1".to_string()),
        ];
        let meme = entetes_pour(&h, "https://a.b/f", "https://a.b/g");
        assert_eq!(meme.len(), 2);
        assert_eq!(meme[1].1, "https://a.b/page?t=1");
        let autre = entetes_pour(&h, "https://a.b/f", "https://cdn.c/g");
        assert_eq!(autre, vec![("Referer", "https://a.b/".to_string())]);
        assert!(etag_eq("W/\"x\"", "\"x\""));
        // Audit L22 : une connexion détachée ne garde pas son socket plus de 10 s.
        assert!(LECTURE_MAX <= Duration::from_secs(10));
    }

    #[test]
    fn noms_uniques() {
        let d = std::env::temp_dir().join(format!("{}-un-{}", crate::APP_NAME, std::process::id()));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.bin"), b"x").unwrap();
        fs::write(d.join("a (1).bin.part"), b"x").unwrap();
        assert_eq!(unique_name(&d, "a.bin"), "a (2).bin");
        assert_eq!(unique_name(&d, "b"), "b");
        let _ = fs::remove_dir_all(&d);
    }
}
