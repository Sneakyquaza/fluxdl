//! Images rangées en un .cbz (bande dessinée : un zip lu dans l'ordre des noms).

use crate::apres::Suivi;
use dlcore::engine;
use std::cmp::Ordering as Ordre;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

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
    let r = ecrire(&part, images, suivi)
        .and_then(|()| engine::renommer_libre(&part, &cible).map_err(Erreur::Ecriture));
    if r.is_err() {
        let _ = fs::remove_file(&part);
    }
    r
}

fn illisible(p: &Path, e: std::io::Error) -> Erreur {
    Erreur::Image(nom(p), e.to_string())
}

fn ecrire(part: &Path, images: &[PathBuf], suivi: &Suivi) -> Result<(), Erreur> {
    let ecriture = |e: &dyn std::fmt::Display| Erreur::Ecriture(e.to_string());
    let f = File::create(part).map_err(|e| ecriture(&e))?;
    let mut z = zip::ZipWriter::new(BufWriter::new(f));
    let chiffres = images.len().to_string().len().max(3);
    let mut buf = vec![0u8; 1 << 16];
    for (i, p) in images.iter().enumerate() {
        let mut src = File::open(p).map_err(|e| illisible(p, e))?;
        let taille = src.metadata().map_err(|e| illisible(p, e))?.len();
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(taille >= u32::MAX as u64);
        z.start_file(format!("{:0chiffres$}.{}", i + 1, extension(p)), o)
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

#[cfg(test)]
mod tests {
    use super::*;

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
