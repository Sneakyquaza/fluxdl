//! Statistiques cumulées : `stats.json` à côté de history.json, séparé de l'historique (vider
//! l'historique ne les efface pas), totaux + par jour local (`JOURS` derniers) + par catégorie.
//!
//! Gain sur une seule connexion : pour un fichier HTTP (ou une vidéo passée par le moteur) fini,
//! le moteur mesure le débit de sa 1re connexion seule pendant une courte phase au départ
//! (`engine::SOLO`), puis estime la durée qu'aurait prise une seule connexion
//! (`engine::Mesure`). Gain moyen = somme des durées estimées / somme des durées réelles ; temps
//! gagné = différence. Non comptés : torrents, yt-dlp seul, limite de débit active, moins de
//! `engine::MESURE_MIN` octets ou de `DUREE_MIN` secondes.

use crate::apres::Categorie;
use crate::historique::Trace;
use crate::store::{self, Entry, Kind, Status};
use dlcore::engine::{Mesure, MESURE_MIN};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const FICHIER: &str = "stats.json";
/// Jours gardés dans `Stats::jours`.
pub const JOURS: i64 = 400;
/// Durée réelle minimale pour compter dans le gain (en dessous, la mesure ne veut rien dire).
pub const DUREE_MIN: f64 = 2.0;

/// Octets et fichiers réussis (un jour, une catégorie).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Compte {
    pub octets: u64,
    pub fichiers: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    /// Taille des fichiers réussis, nombre de réussis et d'échecs (annulés non comptés).
    pub octets: u64,
    pub reussis: u64,
    pub echecs: u64,
    /// Téléchargements mesurés : durées réelles et estimées sur une connexion (s).
    pub mesures: u64,
    pub reel: f64,
    pub seul: f64,
    /// Meilleure vitesse (octets/s, lissée sur 0,5 s), plus gros fichier.
    pub vitesse_max: u64,
    pub plus_gros: u64,
    /// Somme des connexions et nombre de téléchargements HTTP / vidéo (moyenne).
    pub connexions: u64,
    pub avec_connexions: u64,
    /// Jour local (jours depuis 1970) → octets et fichiers.
    pub jours: BTreeMap<i64, Compte>,
    pub categories: BTreeMap<Categorie, Compte>,
}

impl Stats {
    pub fn vide(&self) -> bool {
        self.reussis == 0 && self.echecs == 0
    }

    /// Gain moyen (≥ 1) et temps gagné (s), si au moins un téléchargement est mesuré.
    pub fn gain(&self) -> Option<(f64, f64)> {
        (self.mesures > 0 && self.reel > 0.0).then(|| {
            (
                (self.seul / self.reel).max(1.0),
                (self.seul - self.reel).max(0.0),
            )
        })
    }
}

/// Fin d'un téléchargement, telle que les statistiques la comptent.
pub struct Fin {
    pub ok: bool,
    pub categorie: Categorie,
    pub taille: u64,
    pub jour: i64,
    pub vitesse: u64,
    /// Connexions utilisées (HTTP, vidéo par le moteur), `None` sinon.
    pub connexions: Option<usize>,
    /// (durée réelle, durée estimée sur une connexion), voir `gain_retenu`.
    pub gain: Option<(f64, f64)>,
}

/// Durées (réelle, estimée sur une seule connexion) retenues pour le gain, `None` si le
/// téléchargement ne compte pas : torrent, pas de mesure du moteur (yt-dlp seul), limite de
/// débit active, trop petit ou trop court. `duree` = durée réelle vue par l'appli (préparation
/// d'une vidéo, fusion comprises) : le temps gagné du moteur s'y ajoute, gain ≥ 1×.
pub fn gain_retenu(kind: &Kind, m: Option<Mesure>, duree: f64, octets: u64) -> Option<(f64, f64)> {
    if matches!(kind, Kind::Torrent { .. }) || duree < DUREE_MIN || octets < MESURE_MIN {
        return None;
    }
    let m = m?;
    let seul = m.seul?;
    Some((duree, duree + (seul - m.reel).max(0.0)))
}

/// Compte une fin ; les jours plus vieux que `JOURS` partent.
pub fn noter(s: &mut Stats, f: &Fin) {
    if !f.ok {
        s.echecs += 1;
        return;
    }
    s.reussis += 1;
    s.octets += f.taille;
    s.plus_gros = s.plus_gros.max(f.taille);
    s.vitesse_max = s.vitesse_max.max(f.vitesse);
    if let Some(n) = f.connexions.filter(|&n| n > 0) {
        s.connexions += n as u64;
        s.avec_connexions += 1;
    }
    if let Some((reel, seul)) = f.gain {
        s.mesures += 1;
        s.reel += reel;
        s.seul += seul.max(reel);
    }
    for c in [
        s.jours.entry(f.jour).or_default(),
        s.categories.entry(f.categorie).or_default(),
    ] {
        c.octets += f.taille;
        c.fichiers += 1;
    }
    s.jours.retain(|&j, _| j > f.jour - JOURS);
}

/// Jour local (jours depuis 1970) d'un instant Unix ; `decalage` en minutes (heure locale).
pub fn jour(secondes: u64, decalage: i64) -> i64 {
    (secondes as i64 + decalage * 60).div_euclid(86_400)
}

/// Premier lancement avec les statistiques : comptées depuis l'historique (sans gain mesuré).
pub fn amorcer(h: &[Trace], decalage: i64) -> Stats {
    let mut s = Stats::default();
    for t in h {
        let e = &t.entree;
        if !matches!(e.status, Status::Done | Status::Failed(_)) {
            continue;
        }
        noter(
            &mut s,
            &Fin {
                ok: e.status == Status::Done,
                categorie: t.categorie(),
                taille: taille(e),
                jour: jour(t.fin, decalage),
                vitesse: t.vitesse().unwrap_or(0),
                connexions: (e.kind == Kind::Http).then_some(e.connections),
                gain: None,
            },
        );
    }
    s
}

/// Taille d'un fichier fini (annoncée, sinon écrite).
pub fn taille(e: &Entry) -> u64 {
    e.size.unwrap_or(e.done)
}

/// `None` si absent ou illisible (copié en `.bak`) : à amorcer depuis l'historique.
pub fn charger(d: &Path) -> Option<Stats> {
    let f = d.join(FICHIER);
    let octets = std::fs::read(&f).ok()?;
    let s = serde_json::from_slice(&octets).ok();
    if s.is_none() {
        let _ = std::fs::copy(&f, d.join(format!("{FICHIER}.bak")));
    }
    s
}

pub fn sauver(d: &Path, s: &Stats) {
    store::save_in(d, FICHIER, s);
}

/// Gain lisible : une décimale sous 10× (« 4,2 »), entier au-dessus (« 13 »).
pub fn fois(x: f64, fr: bool) -> String {
    let x = x.max(1.0);
    if (x * 10.0).round() < 100.0 {
        let v = format!("{x:.1}");
        if fr {
            v.replace('.', ",")
        } else {
            v
        }
    } else {
        format!("{x:.0}")
    }
}

/// Durée lisible selon sa grandeur, deux unités au plus (tronquées) : « 45 s », « 42 min »,
/// « 3 h 20 », « 2 j 5 h », « 3 sem 2 j », « 4 mois 1 sem », « 1 an 2 mois » (anglais : 3 h 20 min,
/// 2 d 5 h, 3 wk 2 d, 4 mo 1 wk, 1 yr 2 mo). Mois = 1/12 d'année de 365 jours.
pub fn duree(s: f64, fr: bool) -> String {
    const J: u64 = 86_400;
    const AN: u64 = 365 * J;
    // (secondes, français, français pluriel, anglais)
    const UNITES: [(u64, &str, &str, &str); 7] = [
        (AN, "an", "ans", "yr"),
        (AN / 12, "mois", "mois", "mo"),
        (7 * J, "sem", "sem", "wk"),
        (J, "j", "j", "d"),
        (3600, "h", "h", "h"),
        (60, "min", "min", "min"),
        (1, "s", "s", "s"),
    ];
    let s = s.max(0.0) as u64;
    let nom = |i: usize, n: u64| {
        let (_, f, fp, en) = UNITES[i];
        match (fr, n > 1) {
            (true, true) => fp,
            (true, false) => f,
            _ => en,
        }
    };
    let i = UNITES.iter().position(|u| s >= u.0).unwrap_or(6);
    let a = s / UNITES[i].0;
    // Minutes et secondes : une seule unité.
    if i >= 5 {
        return format!("{a} {}", nom(i, a));
    }
    let b = s % UNITES[i].0 / UNITES[i + 1].0;
    match b {
        0 => format!("{a} {}", nom(i, a)),
        // « 3 h 20 » en français, « 3 h 20 min » en anglais.
        _ if i == 4 && fr => format!("{a} h {b}"),
        _ => format!("{a} {} {b} {}", nom(i, a), nom(i + 1, b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const J: f64 = 86_400.0;
    const AN: f64 = 365.0 * J;
    const MOIS: f64 = AN / 12.0;

    /// Chaque palier à ses bornes, en français et en anglais.
    #[test]
    fn durees_par_palier() {
        let cas: &[(f64, &str, &str)] = &[
            (0.0, "0 s", "0 s"),
            (45.0, "45 s", "45 s"),
            (59.9, "59 s", "59 s"),
            (60.0, "1 min", "1 min"),
            (42.0 * 60.0 + 30.0, "42 min", "42 min"),
            (3599.0, "59 min", "59 min"),
            (3600.0, "1 h", "1 h"),
            (3.0 * 3600.0 + 20.0 * 60.0, "3 h 20", "3 h 20 min"),
            (J - 1.0, "23 h 59", "23 h 59 min"),
            (J, "1 j", "1 d"),
            (2.0 * J + 5.0 * 3600.0, "2 j 5 h", "2 d 5 h"),
            (7.0 * J - 1.0, "6 j 23 h", "6 d 23 h"),
            (7.0 * J, "1 sem", "1 wk"),
            (23.0 * J, "3 sem 2 j", "3 wk 2 d"),
            (MOIS - 1.0, "4 sem 2 j", "4 wk 2 d"),
            (MOIS, "1 mois", "1 mo"),
            (4.0 * MOIS + 7.0 * J, "4 mois 1 sem", "4 mo 1 wk"),
            (AN - 1.0, "11 mois 4 sem", "11 mo 4 wk"),
            (AN, "1 an", "1 yr"),
            (AN + 2.0 * MOIS, "1 an 2 mois", "1 yr 2 mo"),
            (3.0 * AN + MOIS, "3 ans 1 mois", "3 yr 1 mo"),
        ];
        for &(s, fr, en) in cas {
            assert_eq!(duree(s, true), fr, "{s} s");
            assert_eq!(duree(s, false), en, "{s} s");
        }
        assert_eq!(duree(-5.0, true), "0 s");
    }

    #[test]
    fn gain_arrondi() {
        assert_eq!(fois(13.4, true), "13");
        assert_eq!(fois(4.23, true), "4,2");
        assert_eq!(fois(4.23, false), "4.2");
        assert_eq!(fois(9.96, false), "10");
        assert_eq!(fois(9.94, false), "9.9");
        assert_eq!(fois(0.4, false), "1.0");
    }

    fn mesure(reel: f64, seul: Option<f64>) -> Option<Mesure> {
        Some(Mesure { reel, seul })
    }

    /// Torrents, limite active, petits, courts et sans mesure exclus ; gain borné à 1× ; temps
    /// de l'appli (préparation, fusion) ajouté aux deux durées.
    #[test]
    fn gain_retenu_selon_les_cas() {
        let gros = 100 << 20;
        let http = Kind::Http;
        assert_eq!(
            gain_retenu(&http, mesure(9.0, Some(90.0)), 10.0, gros),
            Some((10.0, 91.0))
        );
        // Moins vite qu'une connexion estimée : borné à 1×.
        assert_eq!(
            gain_retenu(&http, mesure(9.0, Some(5.0)), 10.0, gros),
            Some((10.0, 10.0))
        );
        assert_eq!(gain_retenu(&http, mesure(9.0, None), 10.0, gros), None);
        assert_eq!(gain_retenu(&http, None, 10.0, gros), None);
        assert_eq!(
            gain_retenu(&http, mesure(9.0, Some(90.0)), 10.0, MESURE_MIN - 1),
            None
        );
        assert_eq!(
            gain_retenu(&http, mesure(1.0, Some(9.0)), DUREE_MIN - 0.1, gros),
            None
        );
        let torrent = Kind::Torrent {
            hash: "h".into(),
            files: None,
            started: true,
        };
        assert_eq!(
            gain_retenu(&torrent, mesure(9.0, Some(90.0)), 10.0, gros),
            None
        );
        // Cumul pondéré : (91 + 30) / (10 + 30).
        let mut s = Stats::default();
        for g in [Some((10.0, 91.0)), Some((30.0, 30.0)), None] {
            noter(&mut s, &fin(true, 0, g));
        }
        let (x, gagne) = s.gain().unwrap();
        assert!((x - 121.0 / 40.0).abs() < 1e-9);
        assert!((gagne - 81.0).abs() < 1e-9);
        assert_eq!(s.mesures, 2);
        assert_eq!(Stats::default().gain(), None);
    }

    fn fin(ok: bool, jour: i64, gain: Option<(f64, f64)>) -> Fin {
        Fin {
            ok,
            categorie: Categorie::Archives,
            taille: 1000,
            jour,
            vitesse: 500,
            connexions: Some(8),
            gain,
        }
    }

    /// Jour local : le décalage fait changer de jour autour de minuit UTC.
    #[test]
    fn jour_local() {
        let minuit = 20_000 * 86_400;
        assert_eq!(jour(minuit - 60, 0), 19_999);
        assert_eq!(jour(minuit - 60, 60), 20_000);
        assert_eq!(jour(minuit + 60, -120), 19_999);
        assert_eq!(jour(minuit, 0), 20_000);
    }

    fn trace(id: u64, status: Status, fin: u64, nom: &str) -> Trace {
        Trace {
            entree: Entry {
                id,
                url: format!("https://a/{nom}"),
                dir: "/nulle-part".into(),
                name: Some(nom.into()),
                sha256: None,
                connections: 8,
                status,
                size: Some(2_000_000),
                done: 2_000_000,
                kind: Kind::Http,
                referrer: None,
                cookies: None,
                login: false,
                speed_limit_mb: 0.0,
            },
            fin,
            duree: 4,
            recus: 2_000_000,
            chemin: None,
        }
    }

    /// Cumul, jours gardés, amorçage depuis l'historique, remise à zéro, persistance qui
    /// survit à « Vider l'historique ».
    #[test]
    fn cumul_amorcage_remise_a_zero() {
        let mut s = Stats::default();
        noter(&mut s, &fin(true, 1000, None));
        noter(&mut s, &fin(false, 1000, None));
        noter(&mut s, &fin(true, 1000 + JOURS, None));
        assert_eq!((s.reussis, s.echecs, s.octets), (2, 1, 2000));
        assert_eq!(s.jours.keys().copied().collect::<Vec<_>>(), [1000 + JOURS]);
        assert_eq!(s.categories[&Categorie::Archives].fichiers, 2);
        assert_eq!((s.connexions, s.avec_connexions), (16, 2));
        assert_eq!((s.vitesse_max, s.plus_gros), (500, 1000));

        let h = vec![
            trace(1, Status::Done, 86_400 * 3 + 10, "a.zip"),
            trace(
                2,
                Status::Failed("HTTP 500".into()),
                86_400 * 3 + 20,
                "b.iso",
            ),
            trace(3, Status::Canceled, 86_400 * 3 + 30, "c.mp4"),
            trace(4, Status::Done, 86_400 * 4 - 10, "d.iso"),
        ];
        let a = amorcer(&h, 60);
        assert_eq!(
            (a.reussis, a.echecs, a.octets, a.mesures),
            (2, 1, 4_000_000, 0)
        );
        // 4 × 86 400 − 10 s UTC + 1 h = jour 4 en heure locale.
        assert_eq!(a.jours.keys().copied().collect::<Vec<_>>(), [3, 4]);
        assert_eq!(a.categories[&Categorie::ImagesDisque].fichiers, 1);
        assert_eq!(a.vitesse_max, 500_000);
        assert_eq!(a.gain(), None);

        let d = std::env::temp_dir().join(format!("fluxdl-test-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(charger(&d), None);
        crate::historique::sauver(&d, &h);
        sauver(&d, &a);
        // Vider l'historique : les statistiques restent.
        crate::historique::sauver(&d, &[]);
        assert_eq!(charger(&d), Some(a));
        // Remise à zéro : gardée (pas de nouvel amorçage, le fichier existe).
        sauver(&d, &Stats::default());
        assert_eq!(charger(&d), Some(Stats::default()));
        // Anciennes données (champs absents) lues ; fichier abîmé → .bak, à amorcer.
        std::fs::write(d.join(FICHIER), r#"{"octets": 5}"#).unwrap();
        assert_eq!(charger(&d).unwrap().octets, 5);
        std::fs::write(d.join(FICHIER), b"{abime").unwrap();
        assert_eq!(charger(&d), None);
        assert!(d.join("stats.json.bak").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
