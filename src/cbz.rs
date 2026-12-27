//! Images rangées en un .cbz (bande dessinée : un zip lu dans l'ordre des noms) : images du disque
//! (`creer`) ou images d'une page web téléchargées puis assemblées (`Groupe`, `telecharger`).

use crate::apres::Suivi;
use dlcore::engine::{self, Control, Outcome};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering as Ordre;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Images acceptées (extensions en minuscules).
pub const EXTENSIONS: [&str; 7] = ["jpg", "jpeg", "png", "webp", "gif", "avif", "bmp"];

#[derive(Debug, PartialEq)]
pub enum Erreur {
    /// Arrêt demandé : rien ne reste sur le disque.
    Arrete,
    /// Image illisible ou disparue : son nom, le détail du système.
    Image(String, String),
    /// Écriture du .cbz.
    Ecriture(String),
}

fn extension(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn est_image(p: &Path) -> bool {
    EXTENSIONS.contains(&extension(p).as_str())
}

/// Nom de fichier affichable.
pub fn nom(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Ordre naturel, sans casse : une suite de chiffres vaut un nombre (2 avant 10), de longueur
/// quelconque ; à égalité, l'ordre brut.
pub fn naturel(a: &str, b: &str) -> Ordre {
    let (x, y) = (a.to_lowercase(), b.to_lowercase());
    let (mut x, mut y) = (x.as_str(), y.as_str());
    loop {
        let (nx, rx) = nombre(x);
        let (ny, ry) = nombre(y);
        let o = if !nx.is_empty() && !ny.is_empty() {
            (x, y) = (rx, ry);
            let (nx, ny) = (nx.trim_start_matches('0'), ny.trim_start_matches('0'));
            nx.len().cmp(&ny.len()).then_with(|| nx.cmp(ny))
        } else {
            let (mut cx, mut cy) = (x.chars(), y.chars());
            let (p, q) = (cx.next(), cy.next());
            if p.is_none() && q.is_none() {
                return a.cmp(b);
            }
            (x, y) = (cx.as_str(), cy.as_str());
            p.cmp(&q)
        };
        if o.is_ne() {
            return o;
        }
    }
}

/// Chiffres en tête, puis le reste.
fn nombre(s: &str) -> (&str, &str) {
    s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()))
}

/// Ordre des pages : nom sans extension (« 1.jpg » avant « 1 bis.jpg »), puis chemin entier.
pub fn ordre(a: &Path, b: &Path) -> Ordre {
    let base = |p: &Path| {
        p.file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    naturel(&base(a), &base(b)).then_with(|| a.cmp(b))
}

/// Nom de fichier sûr, en .cbz (vide ou réduit à rien → « images.cbz »).
pub fn nom_fichier(saisi: &str) -> String {
    let s = saisi.trim();
    let base = match s.rsplit_once('.') {
        Some((b, e)) if e.eq_ignore_ascii_case("cbz") => b,
        _ => s,
    };
    let base = engine::sanitize(base);
    let base = if base.is_empty() { "images" } else { &base };
    engine::sanitize(&format!("{base}.cbz"))
}

/// Écrit `images` (dans cet ordre, octets intacts, sans compression) dans un .cbz au nom
/// `saisi`, dans le dossier de la 1re image ; renvoie son chemin. Pages renommées « 001.jpg »,
/// « 002.jpg »… pour que tout lecteur garde l'ordre. Écrit d'abord un `.part`, renommé à la fin
/// sans jamais remplacer un fichier (« nom (1).cbz »). Erreur ou arrêt : `.part` effacé.
pub fn creer(images: &[PathBuf], saisi: &str, suivi: &Suivi) -> Result<PathBuf, Erreur> {
    let dir = images
        .first()
        .and_then(|p| p.parent())
        .ok_or_else(|| Erreur::Ecriture("no image".into()))?;
    let mut total = 0;
    for p in images {
        total += fs::metadata(p).map_err(|e| illisible(p, e))?.len();
    }
    suivi.total.store(total, Ordering::Relaxed);
    if engine::espace_libre(dir).is_some_and(|l| l < total) {
        return Err(Erreur::Ecriture(engine::ERR_ESPACE.into()));
    }
    let n = engine::reserve_name(dir, &nom_fichier(saisi)).map_err(Erreur::Ecriture)?;
    let cible = dir.join(n);
    let part = engine::part_path(&cible);
    let pages: Vec<_> = images.iter().map(|p| (p.clone(), extension(p))).collect();
    let r = ecrire(&part, &pages, suivi)
        .and_then(|()| engine::renommer_libre(&part, &cible).map_err(Erreur::Ecriture));
    if r.is_err() {
        let _ = fs::remove_file(&part);
    }
    r
}

fn illisible(p: &Path, e: std::io::Error) -> Erreur {
    Erreur::Image(nom(p), e.to_string())
}

/// Écrit les pages (fichier, extension dans l'archive) dans `part`.
fn ecrire(part: &Path, pages: &[(PathBuf, String)], suivi: &Suivi) -> Result<(), Erreur> {
    let ecriture = |e: &dyn std::fmt::Display| Erreur::Ecriture(e.to_string());
    let f = File::create(part).map_err(|e| ecriture(&e))?;
    let mut z = zip::ZipWriter::new(BufWriter::new(f));
    let mut buf = vec![0u8; 1 << 16];
    for (i, (p, ext)) in pages.iter().enumerate() {
        let mut src = File::open(p).map_err(|e| illisible(p, e))?;
        let taille = src.metadata().map_err(|e| illisible(p, e))?.len();
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(taille >= u32::MAX as u64);
        z.start_file(nom_page(i, pages.len(), ext), o)
            .map_err(|e| ecriture(&e))?;
        loop {
            if suivi.stop.load(Ordering::Relaxed) {
                return Err(Erreur::Arrete);
            }
            let k = src.read(&mut buf).map_err(|e| illisible(p, e))?;
            if k == 0 {
                break;
            }
            z.write_all(&buf[..k]).map_err(|e| ecriture(&e))?;
            suivi.fait.fetch_add(k as u64, Ordering::Relaxed);
        }
    }
    let f = z.finish().map_err(|e| ecriture(&e))?;
    let f = f.into_inner().map_err(|e| ecriture(&e))?;
    f.sync_all().map_err(|e| ecriture(&e))?;
    // Arrêt demandé pendant l'écriture finale : pas de .cbz après coup.
    if suivi.stop.load(Ordering::Relaxed) {
        return Err(Erreur::Arrete);
    }
    Ok(())
}

/// « 001.jpg » : la page `i` (depuis 0) sur `n`.
fn nom_page(i: usize, n: usize, ext: &str) -> String {
    let chiffres = n.to_string().len().max(3);
    format!("{:0chiffres$}.{ext}", i + 1)
}

/// Relit `archive` en entier : mêmes pages, mêmes octets que les fichiers d'origine.
fn relire(archive: &Path, pages: &[(PathBuf, String)], suivi: &Suivi) -> Result<(), Erreur> {
    let mauvais = || Erreur::Ecriture(ERR_RELECTURE.into());
    let f = File::open(archive).map_err(|_| mauvais())?;
    let mut z = zip::ZipArchive::new(BufReader::new(f)).map_err(|_| mauvais())?;
    if z.len() != pages.len() {
        return Err(mauvais());
    }
    let (mut a, mut b) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    for (i, (p, ext)) in pages.iter().enumerate() {
        let mut e = z.by_index(i).map_err(|_| mauvais())?;
        let mut src = File::open(p).map_err(|e| illisible(p, e))?;
        if e.name().ok().as_deref() != Some(nom_page(i, pages.len(), ext).as_str())
            || src.metadata().ok().map(|m| m.len()) != Some(e.size())
        {
            return Err(mauvais());
        }
        loop {
            if suivi.stop.load(Ordering::Relaxed) {
                return Err(Erreur::Arrete);
            }
            // Fin de l'entrée : la crate zip y vérifie aussi le CRC.
            let k = e.read(&mut a).map_err(|_| mauvais())?;
            if k == 0 {
                break;
            }
            src.read_exact(&mut b[..k]).map_err(|_| mauvais())?;
            if a[..k] != b[..k] {
                return Err(mauvais());
            }
        }
    }
    Ok(())
}

// ---- Images d'une page web → un seul .cbz ----

/// Erreurs d'un groupe (textes traduits par l'interface).
pub const ERR_MANQUE: &str = "Some images could not be downloaded.";
pub const ERR_PAS_IMAGE: &str = "This is not an image.";
const ERR_RELECTURE: &str = "The CBZ could not be read back: the images are kept.";
/// Images téléchargées en même temps (le groupe compte pour un seul téléchargement actif).
const EN_PARALLELE: usize = 3;

/// Image d'un groupe, dans l'ordre des pages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub url: String,
    /// Le référent de l'entrée est envoyé pour cette image (même site que la page).
    #[serde(default)]
    pub referent: bool,
    /// En mémoire seulement, comme ceux des autres téléchargements.
    #[serde(skip)]
    pub cookies: Option<String>,
}

/// Images d'une page web à réunir en un .cbz : une seule ligne de la file. Ce qui est déjà
/// téléchargé se lit sur le disque (une image finie porte son nom définitif dans `travail`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Groupe {
    /// Sous-dossier à ce groupe seul, dans le dossier de téléchargement.
    pub travail: String,
    pub pages: Vec<Page>,
    /// Images téléchargées, pour l'affichage.
    #[serde(default)]
    pub faites: usize,
    /// Images en échec au dernier passage : place et raison.
    #[serde(default)]
    pub manque: Vec<(usize, String)>,
    /// « Créer sans ces pages » : le .cbz se fait sans `manque`.
    #[serde(default)]
    pub sans: bool,
}

/// Avancement partagé avec l'interface.
#[derive(Default)]
pub struct Avance {
    pub faites: usize,
    pub manque: Vec<(usize, String)>,
}

fn verrou<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Nom d'origine d'une image d'après son adresse.
fn nom_url(url: &str) -> String {
    engine::name_from_url(url).unwrap_or_else(|| url.to_string())
}

impl Groupe {
    /// Pages dans l'ordre naturel de leur nom ; même nom dans deux dossiers (ch1/1.jpg,
    /// ch2/1.jpg) : par adresse. `nom` : nom du .cbz, déjà nettoyé.
    pub fn new(mut pages: Vec<Page>, nom: &str) -> Self {
        pages.sort_by_cached_key(|p| Cle(nom_url(&p.url), p.url.clone()));
        let base: String = nom.trim_end_matches(".cbz").chars().take(60).collect();
        let jeton = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        Self {
            travail: format!("{} - images {jeton:x}", base.trim_end()),
            pages,
            faites: 0,
            manque: Vec::new(),
            sans: false,
        }
    }

    /// Nom d'origine de la page `i`.
    pub fn nom(&self, i: usize) -> String {
        self.pages
            .get(i)
            .map(|p| engine::sanitize(&nom_url(&p.url)))
            .unwrap_or_default()
    }

    fn dossier(&self, dir: &Path) -> Option<PathBuf> {
        crate::torrent::composant_sur(&self.travail, cfg!(windows)).then(|| dir.join(&self.travail))
    }

    /// Fichier de la page `i` : sa place, jamais un nom venu du site.
    fn fichier(&self, i: usize) -> String {
        let ext = extension(Path::new(&nom_url(&self.pages[i].url)));
        let ext = if EXTENSIONS.contains(&ext.as_str()) {
            &ext
        } else {
            "img"
        };
        format!("{:04}.{ext}", i + 1)
    }

    /// Efface les images du groupe et leurs partiels, puis son dossier s'il est vide ; rien
    /// d'autre.
    pub fn effacer(&self, dir: &Path) {
        let Some(d) = self.dossier(dir) else { return };
        for i in 0..self.pages.len() {
            let f = d.join(self.fichier(i));
            let _ = fs::remove_file(engine::part_path(&f));
            let _ = fs::remove_file(engine::state_path(&f));
            let _ = fs::remove_file(f);
        }
        let _ = fs::remove_file(d.join(ASSEMBLAGE));
        let _ = fs::remove_dir(d);
    }
}

/// .cbz en cours d'écriture, dans le dossier du groupe.
const ASSEMBLAGE: &str = "cbz.part";

/// Clé de tri d'une page : nom, puis adresse.
#[derive(PartialEq, Eq)]
struct Cle(String, String);
impl PartialOrd for Cle {
    fn partial_cmp(&self, o: &Self) -> Option<Ordre> {
        Some(self.cmp(o))
    }
}
impl Ord for Cle {
    fn cmp(&self, o: &Self) -> Ordre {
        ordre(Path::new(&self.0), Path::new(&o.0)).then_with(|| naturel(&self.1, &o.1))
    }
}

/// Vraie image d'après ses premiers octets (jamais le nom ni le type annoncé) : son extension.
fn genre(b: &[u8]) -> Option<&'static str> {
    let a = |i: usize, s: &[u8]| b.get(i..i + s.len()) == Some(s);
    if a(0, b"\xff\xd8\xff") {
        Some("jpg")
    } else if a(0, b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if a(0, b"GIF87a") || a(0, b"GIF89a") {
        Some("gif")
    } else if a(0, b"RIFF") && a(8, b"WEBP") {
        Some("webp")
    } else if a(0, b"BM") && a(6, &[0; 4]) {
        Some("bmp")
    } else if a(4, b"ftyp") && b[8..].chunks(4).any(|m| m == b"avif" || m == b"avis") {
        Some("avif")
    } else {
        None
    }
}

fn genre_fichier(p: &Path) -> Option<&'static str> {
    let mut b = Vec::new();
    File::open(p).ok()?.take(64).read_to_end(&mut b).ok()?;
    genre(&b)
}

/// Télécharge les images manquantes de `g` dans son sous-dossier de `dir` puis, si toutes sont
/// là, écrit « `nom` » (.cbz) dans `dir`, le relit, et seulement alors efface les images. Une
/// image en échec : `ERR_MANQUE`, la liste dans `av`, rien d'effacé (sauf `sans`).
pub fn telecharger(
    g: &Groupe,
    dir: &Path,
    nom: &str,
    referent: Option<&str>,
    connexions: usize,
    ctl: &Arc<Control>,
    av: &Mutex<Avance>,
) -> Result<Outcome, String> {
    let travail = g.dossier(dir).ok_or("unsafe folder name")?;
    let gardees: Vec<usize> = (0..g.pages.len())
        .filter(|i| !(g.sans && g.manque.iter().any(|m| m.0 == *i)))
        .collect();
    if gardees.is_empty() {
        return Err(ERR_MANQUE.into());
    }
    let actifs: Mutex<Vec<Arc<Control>>> = Mutex::new(Vec::new());
    let recus = AtomicU64::new(0);
    let echecs = AtomicUsize::new(0);
    // Vrai : image là et vraie ; faux : arrêt demandé.
    let page = |i: usize| -> Result<bool, String> {
        let p = &g.pages[i];
        let n = g.fichier(i);
        let f = travail.join(&n);
        if !f.is_file() {
            let c = Arc::new(Control::avec_limites(ctl.limites.clone()));
            verrou(&actifs).push(c.clone());
            let mut headers = Vec::new();
            if let Some(r) = referent.filter(|_| p.referent) {
                headers.push(("Referer".to_string(), r.to_string()));
            }
            if let Some(k) = &p.cookies {
                headers.push(("Cookie".to_string(), k.clone()));
            }
            let opts = engine::Options {
                connections: connexions,
                headers,
                mesurer: false,
                ..Default::default()
            };
            let r = engine::run(&p.url, &travail, Some(&n), &opts, &c);
            {
                let mut a = verrou(&actifs);
                a.retain(|x| !Arc::ptr_eq(x, &c));
                recus.fetch_add(c.lock().received, Ordering::Relaxed);
            }
            if r? == Outcome::Stopped {
                return Ok(false);
            }
        }
        if genre_fichier(&f).is_none() {
            // Page web ou autre chose sous un nom d'image : à retélécharger au prochain essai.
            let _ = fs::remove_file(&f);
            return Err(ERR_PAS_IMAGE.into());
        }
        Ok(true)
    };
    let suivante = AtomicUsize::new(0);
    std::thread::scope(|s| {
        let fils: Vec<_> = (0..EN_PARALLELE.min(gardees.len()))
            .map(|_| {
                s.spawn(|| {
                    while !ctl.stop.load(Ordering::Relaxed) {
                        let Some(&i) = gardees.get(suivante.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        match page(i) {
                            Ok(true) => verrou(av).faites += 1,
                            Ok(false) => break,
                            Err(m) => {
                                echecs.fetch_add(1, Ordering::Relaxed);
                                let mut a = verrou(av);
                                a.manque.push((i, m));
                                a.manque.sort();
                            }
                        }
                    }
                })
            })
            .collect();
        while !fils.iter().all(|f| f.is_finished()) {
            std::thread::sleep(Duration::from_millis(50));
            let a = verrou(&actifs);
            let n =
                recus.load(Ordering::Relaxed) + a.iter().map(|c| c.lock().received).sum::<u64>();
            if ctl.stop.load(Ordering::Relaxed) {
                a.iter().for_each(|c| c.request_stop());
            }
            drop(a);
            octets(ctl, n);
        }
    });
    octets(ctl, recus.load(Ordering::Relaxed));
    if ctl.stop.load(Ordering::Relaxed) {
        return Ok(Outcome::Stopped);
    }
    if echecs.load(Ordering::Relaxed) > 0 {
        return Err(ERR_MANQUE.into());
    }
    let pages: Vec<(PathBuf, String)> = gardees
        .iter()
        .map(|&i| {
            let f = travail.join(g.fichier(i));
            let ext = genre_fichier(&f).ok_or(ERR_PAS_IMAGE)?;
            Ok((f, ext.to_string()))
        })
        .collect::<Result<_, String>>()?;
    let total: u64 = pages
        .iter()
        .filter_map(|p| fs::metadata(&p.0).ok())
        .map(|m| m.len())
        .sum();
    if engine::espace_libre(dir).is_some_and(|l| l < total) {
        return Err(engine::ERR_ESPACE.into());
    }
    // Écrit et relu dans le dossier du groupe : jamais un .cbz abîmé sous son nom définitif.
    let part = travail.join(ASSEMBLAGE);
    let suivi = Suivi::default();
    let r = std::thread::scope(|s| {
        let h =
            s.spawn(|| ecrire(&part, &pages, &suivi).and_then(|()| relire(&part, &pages, &suivi)));
        while !h.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
            if ctl.stop.load(Ordering::Relaxed) {
                suivi.stop.store(true, Ordering::Relaxed);
            }
        }
        h.join()
            .unwrap_or_else(|_| Err(Erreur::Ecriture("panic".into())))
    });
    let r = match r {
        Ok(()) => {
            // raccourci : arrêt brutal entre ce renommage et l'effacement → au lancement suivant un
            // 2e « nom (1).cbz » ; noter le nom final dans le dossier du groupe si ça arrive.
            engine::renommer_libre(&part, &dir.join(engine::unique_name(dir, nom)))
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            match e {
                Erreur::Arrete => return Ok(Outcome::Stopped),
                Erreur::Image(n, d) => Err(format!("{n}: {d}")),
                Erreur::Ecriture(m) => Err(m),
            }
        }
    }?;
    g.effacer(dir);
    let taille = fs::metadata(&r).map_or(total, |m| m.len());
    octets(ctl, taille);
    ctl.lock().size = Some(taille);
    Ok(Outcome::Done(r))
}

/// Octets reçus, dans l'état lu par la liste (débit, avancement).
fn octets(ctl: &Control, n: u64) {
    let mut l = ctl.lock();
    l.received = n;
    l.segments = vec![engine::Segment {
        pos: n,
        end: n,
        ..Default::default()
    }];
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Contenu d'une fausse image jpg (signature vraie), distinct par `n`.
    pub fn jpg(n: u8) -> Vec<u8> {
        let mut v = b"\xff\xd8\xff\xe0".to_vec();
        v.extend(vec![n; 5000 + n as usize]);
        v
    }

    /// Serveur local : chemin → (code, type, corps) ; 404 sinon. Rend « http://127.0.0.1:port ».
    pub type Reponses = Arc<Mutex<std::collections::HashMap<String, (u16, String, Vec<u8>)>>>;
    pub fn site() -> (String, Reponses) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let r = Reponses::default();
        let r2 = r.clone();
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let r = r2.clone();
                std::thread::spawn(move || {
                    let (mut d, mut b) = (Vec::new(), [0u8; 4096]);
                    while !d.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut b) {
                            Ok(n) if n > 0 => d.extend_from_slice(&b[..n]),
                            _ => return,
                        }
                    }
                    let t = String::from_utf8_lossy(&d).into_owned();
                    let c = t.split(' ').nth(1).unwrap_or("").to_string();
                    let (code, genre, corps) = verrou(&r).get(&c).cloned().unwrap_or((
                        404,
                        "text/plain".into(),
                        b"non".to_vec(),
                    ));
                    let tete = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: {genre}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        corps.len()
                    );
                    let _ = s
                        .write_all(tete.as_bytes())
                        .and_then(|()| s.write_all(&corps));
                });
            }
        });
        (base, r)
    }

    pub fn servir(r: &Reponses, chemin: &str, genre: &str, corps: Vec<u8>) {
        verrou(r).insert(chemin.into(), (200, genre.into(), corps));
    }

    pub fn retirer(r: &Reponses, chemin: &str) {
        verrou(r).remove(chemin);
    }

    fn page(url: String) -> Page {
        Page {
            url,
            referent: false,
            cookies: None,
        }
    }

    fn lancer(g: &mut Groupe, d: &Path) -> Result<Outcome, String> {
        let av = Mutex::new(Avance {
            faites: 0,
            manque: if g.sans { g.manque.clone() } else { Vec::new() },
        });
        let r = telecharger(g, d, "Tome.cbz", None, 4, &Arc::default(), &av);
        let a = av.into_inner().unwrap();
        (g.faites, g.manque) = (a.faites, a.manque);
        r
    }

    fn contenu(c: &Path) -> Vec<(String, Vec<u8>)> {
        let mut z = zip::ZipArchive::new(File::open(c).unwrap()).unwrap();
        (0..z.len())
            .map(|i| {
                let mut f = z.by_index(i).unwrap();
                let mut v = Vec::new();
                f.read_to_end(&mut v).unwrap();
                (f.name().unwrap().to_string(), v)
            })
            .collect()
    }

    #[test]
    fn ordre_des_pages_et_genres() {
        let g = |u: &[&str]| {
            let p = u.iter().map(|u| page(u.to_string())).collect();
            let g = Groupe::new(p, "../Tome 1.cbz");
            g.pages.into_iter().map(|p| p.url).collect::<Vec<_>>()
        };
        assert_eq!(
            g(&["http://a/10.jpg", "http://a/2.jpg?x=9", "http://b/1.jpg"]),
            ["http://b/1.jpg", "http://a/2.jpg?x=9", "http://a/10.jpg"]
        );
        // Même nom : par adresse, nombres compris ; quel que soit l'ordre d'arrivée.
        let attendu = [
            "http://a/ch1/1.jpg",
            "http://a/ch2/1.jpg",
            "http://a/ch10/1.jpg",
            "http://a/ch1/2.jpg",
        ];
        let mut u = attendu;
        for _ in 0..4 {
            u.rotate_left(1);
            assert_eq!(g(&u), attendu);
        }
        assert_eq!(
            g(&["http://a/v.php?p=10", "http://a/v.php?p=9"]),
            ["http://a/v.php?p=9", "http://a/v.php?p=10"]
        );
        assert_eq!(genre(&jpg(1)), Some("jpg"));
        assert_eq!(genre(b"\x89PNG\r\n\x1a\nxxxx"), Some("png"));
        assert_eq!(genre(b"RIFF\x01\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(genre(b"\0\0\0\x20ftypavif\0\0\0\0"), Some("avif"));
        for b in [
            &b"<!doctype html>"[..],
            b"",
            b"\xff",
            b"\0\0\0\x20ftypmp42",
            b"BMx",
        ] {
            assert_eq!(genre(b), None);
        }
    }

    /// Groupe entier : ordre, octets, noms doublés, type réel ; seuls les fichiers du groupe
    /// partent ; rien d'écrasé.
    #[test]
    fn groupe_complet() {
        let d = dossier("groupe");
        let (base, r) = site();
        for (c, n) in [
            ("/a/10.jpg", 10),
            ("/a/2.jpg", 2),
            ("/a/1.jpg", 1),
            ("/b/1.jpg", 11),
        ] {
            servir(&r, c, "image/jpeg", jpg(n));
        }
        // Sans extension dans l'adresse : le type vient du contenu.
        servir(
            &r,
            "/v?3",
            "application/octet-stream",
            b"\x89PNG\r\n\x1a\nxyz".to_vec(),
        );
        let urls = ["/a/10.jpg", "/v?3", "/a/2.jpg", "/b/1.jpg", "/a/1.jpg"];
        let pages = urls.iter().map(|u| page(format!("{base}{u}"))).collect();
        let mut g = Groupe::new(pages, "Tome.cbz");
        fs::write(d.join("Tome.cbz"), b"a garder").unwrap();
        fs::write(d.join("0001.jpg"), b"a garder").unwrap();
        // Fichier d'un autre dans le dossier du groupe : ni lui ni le dossier ne partent.
        let travail = d.join(&g.travail);
        fs::create_dir(&travail).unwrap();
        fs::write(travail.join("note.txt"), b"a garder").unwrap();
        let c = d.join("Tome (1).cbz");
        assert_eq!(lancer(&mut g, &d), Ok(Outcome::Done(c.clone())));
        assert_eq!((g.faites, g.manque.len()), (5, 0));
        let v = contenu(&c);
        let noms: Vec<_> = v.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(
            noms,
            ["001.jpg", "002.jpg", "003.jpg", "004.jpg", "005.png"]
        );
        let octets = [jpg(1), jpg(11), jpg(2), jpg(10)];
        assert!(v.iter().zip(&octets).all(|(a, b)| a.1 == *b));
        assert_eq!(fichiers(&travail), ["note.txt"]);
        assert_eq!(fs::read(d.join("Tome.cbz")).unwrap(), b"a garder");
        assert_eq!(fs::read(d.join("0001.jpg")).unwrap(), b"a garder");
        let _ = fs::remove_dir_all(&d);
    }

    /// 404 et page web déguisée en jpg : pas de .cbz, images gardées, échecs nommés ; l'image
    /// revenue, l'essai suivant finit ; sinon « sans ces pages ».
    #[test]
    fn groupe_en_echec() {
        let d = dossier("echec");
        let (base, r) = site();
        for n in 1..=5u8 {
            servir(&r, &format!("/{n}.jpg"), "image/jpeg", jpg(n));
        }
        retirer(&r, "/2.jpg");
        servir(
            &r,
            "/4.jpg",
            "image/jpeg",
            b"<!doctype html><p>Interdit".to_vec(),
        );
        let pages = (1..=5).map(|n| page(format!("{base}/{n}.jpg"))).collect();
        let mut g = Groupe::new(pages, "Tome.cbz");
        assert_eq!(lancer(&mut g, &d), Err(ERR_MANQUE.into()));
        assert_eq!(g.faites, 3);
        assert_eq!(g.manque.iter().map(|m| m.0).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(
            (g.nom(1).as_str(), g.manque[1].1.as_str()),
            ("2.jpg", ERR_PAS_IMAGE)
        );
        assert!(g.manque[0].1.contains("404"));
        let travail = d.join(&g.travail);
        assert_eq!(fichiers(&d), [g.travail.clone()]);
        assert_eq!(fichiers(&travail), ["0001.jpg", "0003.jpg", "0005.jpg"]);
        // En pause : rien d'écrit, rien d'effacé.
        let c = Arc::new(Control::default());
        c.request_stop();
        let o = telecharger(&g, &d, "Tome.cbz", None, 4, &c, &Mutex::default());
        assert_eq!(o, Ok(Outcome::Stopped));
        assert_eq!(fichiers(&travail).len(), 3);
        // Images déjà là : pas redemandées au site.
        servir(&r, "/2.jpg", "image/jpeg", jpg(2));
        retirer(&r, "/1.jpg");
        assert_eq!(lancer(&mut g, &d), Err(ERR_MANQUE.into()));
        assert_eq!(g.manque.iter().map(|m| m.0).collect::<Vec<_>>(), [3]);
        g.sans = true;
        let c = d.join("Tome.cbz");
        assert_eq!(lancer(&mut g, &d), Ok(Outcome::Done(c.clone())));
        assert_eq!(g.manque.len(), 1, "la page absente reste dite");
        let v: Vec<_> = contenu(&c).into_iter().map(|x| x.1).collect();
        assert_eq!(v, [jpg(1), jpg(2), jpg(3), jpg(5)]);
        assert_eq!(fichiers(&d), ["Tome.cbz"]);
        let _ = fs::remove_dir_all(&d);
    }

    /// Archive abîmée : vue à la relecture ; dossier de travail trafiqué : refusé.
    #[test]
    fn relecture_et_dossier_sur() {
        let d = dossier("relire");
        let v = images(&d, &["1.jpg".into(), "2.jpg".into()]);
        let pages: Vec<_> = v.iter().map(|p| (p.clone(), "jpg".to_string())).collect();
        let (a, s) = (d.join("a.zip"), Suivi::default());
        ecrire(&a, &pages, &s).unwrap();
        assert_eq!(relire(&a, &pages, &s), Ok(()));
        let mut o = fs::read(&a).unwrap();
        o[500] ^= 1;
        fs::write(&a, o).unwrap();
        assert!(relire(&a, &pages, &s).is_err());
        let mut g = Groupe::new(vec![page("http://127.0.0.1:1/1.jpg".into())], "x.cbz");
        g.travail = "..".into();
        assert!(lancer(&mut g, &d).is_err());
        g.effacer(&d);
        assert!(d.join("1.jpg").exists());
        let _ = fs::remove_dir_all(&d);
    }

    fn dossier(nom: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fluxdl-test-cbz-{nom}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn trie(noms: &[&str]) -> Vec<String> {
        let mut v: Vec<PathBuf> = noms.iter().map(PathBuf::from).collect();
        v.sort_by(|a, b| ordre(a, b));
        v.iter().map(|p| nom(p)).collect()
    }

    /// Images `noms` au contenu distinct (plus d'un tampon de lecture).
    fn images(d: &Path, noms: &[String]) -> Vec<PathBuf> {
        noms.iter()
            .enumerate()
            .map(|(i, n)| {
                let p = d.join(n);
                fs::write(&p, vec![i as u8 + 1; 70_000 + i]).unwrap();
                p
            })
            .collect()
    }

    fn fichiers(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(d)
            .unwrap()
            .map(|f| nom(&f.unwrap().path()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn tri_naturel() {
        let melange =
            [10, 3, 17, 1, 12, 5, 2, 9, 16, 4, 11, 8, 15, 6, 14, 7, 13].map(|i| format!("{i}.jpg"));
        let melange: Vec<&str> = melange.iter().map(String::as_str).collect();
        let attendu: Vec<String> = (1..=17).map(|i| format!("{i}.jpg")).collect();
        assert_eq!(trie(&melange), attendu);
        assert_eq!(
            trie(&[
                "Page 10.png",
                "page 2.JPG",
                "cover.jpg",
                "page 2 bis.jpg",
                "page 02.jpg"
            ]),
            [
                "cover.jpg",
                "page 02.jpg",
                "page 2.JPG",
                "page 2 bis.jpg",
                "Page 10.png"
            ]
        );
        // Nombres plus longs que u64 ; accents ; chiffres seuls contre lettres.
        let long = format!("{}1.jpg", "9".repeat(40));
        let plus = format!("{}2.jpg", "9".repeat(40));
        assert_eq!(
            trie(&[&plus, "É2.jpg", &long, "é10.jpg", "7.jpg"]),
            ["7.jpg", &long, &plus, "É2.jpg", "é10.jpg"]
        );
        assert_eq!(naturel("a1", "a1"), Ordre::Equal);
    }

    #[test]
    fn noms_surs() {
        assert_eq!(nom_fichier("Tome 1"), "Tome 1.cbz");
        assert_eq!(nom_fichier(" Tome 1.CBZ "), "Tome 1.cbz");
        assert_eq!(nom_fichier("../a:b"), "_a_b.cbz");
        assert_eq!(nom_fichier("  "), "images.cbz");
        assert_eq!(nom_fichier("con"), "_con.cbz");
        assert!(nom_fichier(&"é".repeat(300)).ends_with(".cbz"));
        assert!(est_image(Path::new("a.JPeG")) && !est_image(Path::new("a.txt")));
        assert!(!est_image(Path::new("jpg")));
    }

    #[test]
    fn contenu_et_pas_d_ecrasement() {
        let d = dossier("contenu");
        let mut noms: Vec<String> = (1..=17).map(|i| format!("{i}.jpg")).collect();
        noms[4] = "5.PNG".into();
        let v = images(&d, &noms);
        fs::write(d.join("Tome.cbz"), b"a garder").unwrap();
        let s = Suivi::default();
        let c = creer(&v, "Tome", &s).unwrap();
        assert_eq!(c, d.join("Tome (1).cbz"));
        assert_eq!(fs::read(d.join("Tome.cbz")).unwrap(), b"a garder");
        assert_eq!(
            s.fait.load(Ordering::Relaxed),
            s.total.load(Ordering::Relaxed)
        );
        let mut z = zip::ZipArchive::new(File::open(&c).unwrap()).unwrap();
        assert_eq!(z.len(), 17);
        for (i, p) in v.iter().enumerate() {
            let mut f = z.by_index(i).unwrap();
            let ext = if i == 4 { "png" } else { "jpg" };
            assert_eq!(f.name().unwrap(), format!("{:03}.{ext}", i + 1));
            assert_eq!(f.compression(), zip::CompressionMethod::Stored);
            let mut lu = Vec::new();
            f.read_to_end(&mut lu).unwrap();
            // Octets intacts, image source toujours là.
            assert_eq!(lu, fs::read(p).unwrap());
        }
        assert_eq!(fichiers(&d).len(), 19);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn image_manquante_ou_arret_ne_laisse_rien() {
        let d = dossier("erreur");
        let mut v = images(&d, &["1.jpg".into(), "2.jpg".into()]);
        v.push(d.join("3.jpg"));
        let r = creer(&v, "x", &Suivi::default());
        assert!(matches!(r, Err(Erreur::Image(n, _)) if n == "3.jpg"));
        // Illisible en cours de route (un dossier s'ouvre mais ne se lit pas sous Linux).
        fs::create_dir(d.join("3.jpg")).unwrap();
        let r = creer(&v, "x", &Suivi::default());
        assert!(matches!(r, Err(Erreur::Image(n, _)) if n == "3.jpg"));
        v.pop();
        let s = Suivi::default();
        s.stop.store(true, Ordering::Relaxed);
        assert_eq!(creer(&v, "x", &s), Err(Erreur::Arrete));
        assert!(creer(&[], "x", &Suivi::default()).is_err());
        assert_eq!(fichiers(&d), ["1.jpg", "2.jpg", "3.jpg"]);
        let _ = fs::remove_dir_all(&d);
    }
}
