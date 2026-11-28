//! Page Stats : gain sur une seule connexion, totaux, 30 derniers jours, répartition par type,
//! records (`crate::stats`, stats.json : survit à « Vider l'historique »).

use super::*;

/// Jours du graphe (aujourd'hui compris).
const JOURS_GRAPHE: i64 = 30;
const ECART: f32 = 12.0;

impl App {
    pub(super) fn page_stats(&mut self, ui: &mut Ui) {
        let l = self.settings.lang;
        ui.set_max_width(ui.available_width().min(900.0));
        let r = self.page_title(ui, t(l, "Stats"), None);
        if !self.stats.vide() {
            let txt = t(l, "Reset the stats");
            let w = ui
                .painter()
                .layout_no_wrap(txt.into(), demi(13.5), TEXTE)
                .size()
                .x
                + 52.0;
            let b = Rect::from_min_size(pos2(r.right() - w, r.center().y - 17.0), vec2(w, 34.0));
            let rep = a_la_place(ui, b, |ui| {
                bouton_secondaire(ui, txt, Some(Icone::Fermer), vec2(w, 34.0))
            });
            if rep.clicked() && self.modale.is_none() {
                self.modale = Some(Modale::RemettreStats);
            }
        }
        ui.add_space(18.0);
        let s = &self.stats;
        if s.vide() {
            carte(ui, Margin::symmetric(24, 22), |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                    tuile_icone(
                        ui.painter(),
                        r,
                        Icone::Graphe,
                        gel_de(rgb(0x3f, 0xb0, 0x8a)),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(t(l, "No stats yet: download a file"))
                            .font(demi(17.0))
                            .color(TITRE),
                    );
                    ui.label(
                        egui::RichText::new(t(
                            l,
                            "Totals, the chart of the last 30 days and the time saved appear here.",
                        ))
                        .font(moyen(13.5))
                        .color(TEXTE),
                    );
                });
            });
            return;
        }
        let aujourdhui = stats::jour(secondes(), decalage_local());
        let mut defile = egui::ScrollArea::vertical()
            .id_salt("stats")
            .auto_shrink([false, false]);
        if let Some(y) = self.defile {
            defile = defile.vertical_scroll_offset(y);
        }
        defile.show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            carte_gain(ui, l, s);
            ui.add_space(ECART);
            let echecs = if s.echecs > 0 {
                gel_de(DANGER)
            } else {
                gel_de(rgb(0x9a, 0xaa, 0xbd))
            };
            tuiles(
                ui,
                &[
                    (Icone::Telecharger, GEL_VERT, "Downloaded", octets(s.octets)),
                    (Icone::Dossier, GEL_BLEU, "Succeeded", s.reussis.to_string()),
                    (Icone::Fermer, echecs, "Failures", s.echecs.to_string()),
                ],
                l,
            );
            ui.add_space(ECART);
            graphe_jours(ui, l, s, aujourdhui);
            ui.add_space(ECART);
            repartition(ui, l, s);
            ui.add_space(ECART);
            let moyenne = match s.avec_connexions {
                0 => "—".to_string(),
                n => stats::fois(s.connexions as f64 / n as f64, l == Lang::Fr),
            };
            tuiles(
                ui,
                &[
                    (
                        Icone::Eclair,
                        GEL_BLEU,
                        "Best speed",
                        format!("{}/s", octets(s.vitesse_max)),
                    ),
                    (
                        Icone::Copier,
                        gel_de(rgb(0x5f, 0x86, 0xb0)),
                        "Largest file",
                        octets(s.plus_gros),
                    ),
                    (
                        Icone::Comparatif,
                        gel_de(rgb(0x4f, 0xa8, 0xb8)),
                        "Average connections",
                        moyenne,
                    ),
                ],
                l,
            );
            ui.add_space(8.0);
        });
    }
}

/// En tête : « ≈ 13× plus vite qu'avec une seule connexion » et le temps gagné, en gros (le
/// chiffre monte depuis 1× à l'ouverture), « estimation » avec la méthode en infobulle.
fn carte_gain(ui: &mut Ui, l: Lang, s: &Stats) {
    let fr = l == Lang::Fr;
    carte(ui, Margin::same(20), |ui| {
        let w = ui.available_width();
        ui.set_width(w);
        let k = anim::impulsion(ui.ctx(), egui::Id::unique("stats_gain"), true, 0.9, true)
            .map_or(1.0, anim::sortie_cubique) as f64;
        let haut = ui.cursor().min;
        match s.gain() {
            Some((x, gagne)) => {
                let (zr, _) = ui.allocate_exact_size(vec2(w, 72.0), Sense::hover());
                let gros = texte(
                    ui,
                    zr.left_center() + vec2(-3.0, 0.0),
                    Align2::LEFT_CENTER,
                    &format!("≈ {}×", stats::fois(1.0 + (x - 1.0) * k, fr)),
                    affiche(64.0),
                    TITRE,
                );
                ui.painter().text(
                    pos2(zr.left() + gros + 16.0, zr.center().y + 4.0),
                    Align2::LEFT_CENTER,
                    t(l, "faster than a single connection"),
                    demi(19.0),
                    TEXTE,
                );
                ui.add_space(6.0);
                let (zr, _) = ui.allocate_exact_size(vec2(w, 40.0), Sense::hover());
                let d = texte(
                    ui,
                    zr.left_center(),
                    Align2::LEFT_CENTER,
                    &stats::duree(gagne * k, fr),
                    affiche(34.0),
                    ACCENT,
                );
                texte(
                    ui,
                    pos2(zr.left() + d + 12.0, zr.center().y + 3.0),
                    Align2::LEFT_CENTER,
                    &format!(
                        "{} · {} {} {}",
                        t(l, "of waiting saved"),
                        t(l, "measured on"),
                        s.mesures,
                        compte(l, s.mesures as usize, "downloads")
                    ),
                    moyen(14.0),
                    TEXTE2,
                );
            }
            None => {
                let (zr, _) = ui.allocate_exact_size(vec2(w, 30.0), Sense::hover());
                texte(
                    ui,
                    zr.left_center(),
                    Align2::LEFT_CENTER,
                    t(l, "Gain not measured yet"),
                    demi(19.0),
                    TITRE,
                );
                let g = ui.painter().layout(
                    t(
                        l,
                        "It is measured on the next files of 8 MB or more downloaded over several connections (not torrents, not with a speed limit).",
                    )
                    .into(),
                    moyen(13.5),
                    TEXTE2,
                    w - 120.0,
                );
                let (zr, _) = ui.allocate_exact_size(vec2(w, g.size().y + 4.0), Sense::hover());
                ui.painter().galley(zr.min + vec2(0.0, 4.0), g, TEXTE2);
            }
        }
        // « estimation » discret en haut à droite, méthode en infobulle.
        let txt = t(l, "estimate");
        let lw = ui
            .painter()
            .layout_no_wrap(txt.into(), regulier(12.0), TEXTE3)
            .size()
            .x;
        let r = Rect::from_min_size(pos2(haut.x + w - lw - 22.0, haut.y), vec2(lw + 22.0, 18.0));
        let rep = ui.interact(r, egui::Id::unique("stats_methode"), Sense::hover());
        let c = mix(TEXTE3, ACCENT, survol(ui, &rep));
        let p = ui.painter();
        p.text(r.left_center(), Align2::LEFT_CENTER, txt, regulier(12.0), c);
        let rond = pos2(r.right() - 7.0, r.center().y);
        p.circle_stroke(rond, 6.5, Stroke::new(1.1, c));
        p.text(rond, Align2::CENTER_CENTER, "i", demi(10.5), c);
        rep.on_hover_text(t(
            l,
            "Estimate. For each file downloaded over HTTP (and each video that fluxdl downloads itself), the first connection works alone for one second while its speed is measured, then the others join. Time on a single connection = time before the first byte + size ÷ that speed. Gain = total estimated time ÷ total real time of the measured downloads; time saved = the difference. Not counted: torrents, videos downloaded by yt-dlp alone, downloads with a speed limit, files under 8 MB or done in under 2 s, downloads from before this version. A server that is slow at the start makes the gain look higher, a connection already at the line's full speed makes it look lower.",
        ));
    });
}

/// Rangée de petites cartes égales : icône, libellé, valeur en grand.
fn tuiles(ui: &mut Ui, items: &[(Icone, Gel, &'static str, String)], l: Lang) {
    let n = items.len() as f32;
    let cw = ((ui.available_width() - ECART * (n - 1.0)) / n).floor();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = ECART;
        for (ic, g, nom, val) in items {
            ui.allocate_ui(vec2(cw, 90.0), |ui| {
                carte(ui, Margin::symmetric(16, 14), |ui| {
                    let w = cw - 32.0;
                    ui.set_width(w);
                    let (r, _) = ui.allocate_exact_size(vec2(w, 62.0), Sense::hover());
                    tuile_icone(
                        ui.painter(),
                        Rect::from_min_size(r.min, Vec2::splat(24.0)),
                        *ic,
                        *g,
                    );
                    // Libellé sur deux lignes au besoin (fenêtre étroite), centré sur l'icône.
                    let gl = ui
                        .painter()
                        .layout(t(l, nom).into(), moyen(13.0), TEXTE2, w - 34.0);
                    ui.painter().galley(
                        pos2(r.left() + 34.0, r.top() + 12.0 - gl.size().y / 2.0),
                        gl,
                        TEXTE2,
                    );
                    let gv = ligne(ui, val.as_str(), affiche(26.0), TEXTE, w);
                    ui.painter()
                        .galley(pos2(r.left(), r.bottom() - gv.size().y), gv, TEXTE);
                });
            });
        }
    });
}

/// Barres des 30 derniers jours (octets par jour local), en gel ; aujourd'hui en vert. Elles
/// montent en cascade à l'ouverture ; survol = barre éclairée + infobulle (date, taille, fichiers).
fn graphe_jours(ui: &mut Ui, l: Lang, s: &Stats, aujourdhui: i64) {
    let fr = l == Lang::Fr;
    let date = |j: i64| {
        let d = historique::date(j as u64 * 86_400, 0, fr);
        d.split(' ').next().unwrap_or("").to_string()
    };
    carte(ui, Margin::same(20), |ui| {
        let w = ui.available_width();
        ui.set_width(w);
        let jours: Vec<(i64, stats::Compte)> = (aujourdhui - JOURS_GRAPHE + 1..=aujourdhui)
            .map(|j| (j, s.jours.get(&j).copied().unwrap_or_default()))
            .collect();
        let total: u64 = jours.iter().map(|j| j.1.octets).sum();
        let (tr, _) = ui.allocate_exact_size(vec2(w, 22.0), Sense::hover());
        texte(
            ui,
            tr.left_center(),
            Align2::LEFT_CENTER,
            t(l, "Last 30 days"),
            demi(15.0),
            TITRE,
        );
        texte(
            ui,
            tr.right_center(),
            Align2::RIGHT_CENTER,
            &octets(total),
            demi(14.0),
            TEXTE2,
        );
        ui.add_space(10.0);
        let max = jours.iter().map(|j| j.1.octets).max().unwrap_or(0).max(1);
        let (zone, _) = ui.allocate_exact_size(vec2(w, 150.0), Sense::hover());
        // Marge à gauche pour les valeurs des repères (jamais sous les barres).
        let g = Rect::from_min_max(zone.min + vec2(62.0, 8.0), zone.max);
        let p = ui.painter().clone();
        // Repères : maximum et moitié.
        for (f, v) in [(1.0, max), (0.5, max / 2)] {
            let y = g.bottom() - g.height() * f;
            p.line_segment(
                [pos2(g.left(), y), pos2(g.right(), y)],
                Stroke::new(1.0, nuit(22)),
            );
            p.text(
                pos2(g.left() - 8.0, y),
                Align2::RIGHT_CENTER,
                octets(v),
                regulier(11.0),
                TEXTE3,
            );
        }
        let k = anim::impulsion(ui.ctx(), egui::Id::unique("stats_barres"), true, 0.8, true);
        let pas = g.width() / JOURS_GRAPHE as f32;
        let bw = (pas * 0.64).min(22.0);
        for (i, (j, c)) in jours.iter().enumerate() {
            let x = g.left() + pas * (i as f32 + 0.5);
            let col = Rect::from_center_size(pos2(x, g.center().y), vec2(pas, g.height()));
            let rep = ui.interact(col, egui::Id::unique(("stats_jour", i)), Sense::hover());
            let h = survol(ui, &rep);
            selection(&p, col.expand2(vec2(-1.0, 4.0)), 6.0, 0.6 * h);
            // Cascade de gauche à droite.
            let ki = k.map_or(1.0, |k| {
                anim::sortie_cubique(
                    (k * 1.5 - i as f32 / JOURS_GRAPHE as f32 * 0.5).clamp(0.0, 1.0),
                )
            });
            let hb = if c.octets > 0 {
                (c.octets as f32 / max as f32 * g.height()).max(4.0) * ki
            } else {
                0.0
            };
            if hb >= 1.0 {
                let b = Rect::from_min_max(
                    pos2(x - bw / 2.0, g.bottom() - hb),
                    pos2(x + bw / 2.0, g.bottom()),
                );
                let gl = if *j == aujourdhui { GEL_VERT } else { GEL_BLEU };
                gel_anime(&p, b, (bw / 2.0).min(5.0).min(hb / 2.0), gl, false, 0.0, h);
            } else {
                // Jour vide : petit trait sur la ligne de base.
                p.line_segment(
                    [
                        pos2(x - bw / 2.0, g.bottom() - 1.0),
                        pos2(x + bw / 2.0, g.bottom() - 1.0),
                    ],
                    Stroke::new(2.0, nuit(30)),
                );
            }
            let n = c.fichiers as usize;
            rep.on_hover_text(format!(
                "{}\n{} · {n} {}",
                date(*j),
                octets(c.octets),
                compte(l, n, "files")
            ));
        }
        p.line_segment(
            [pos2(g.left(), g.bottom()), pos2(g.right(), g.bottom())],
            Stroke::new(1.0, nuit(60)),
        );
        ui.add_space(6.0);
        let (br, _) = ui.allocate_exact_size(vec2(w, 16.0), Sense::hover());
        texte(
            ui,
            br.left_center() + vec2(62.0, 0.0),
            Align2::LEFT_CENTER,
            &date(aujourdhui - JOURS_GRAPHE + 1),
            regulier(12.0),
            TEXTE3,
        );
        texte(
            ui,
            br.right_center(),
            Align2::RIGHT_CENTER,
            t(l, "Today"),
            regulier(12.0),
            TEXTE3,
        );
    });
}

/// Répartition par type (catégories du tri, en octets) : barres horizontales avec pourcentages,
/// plus gros d'abord.
fn repartition(ui: &mut Ui, l: Lang, s: &Stats) {
    carte(ui, Margin::same(20), |ui| {
        let w = ui.available_width();
        ui.set_width(w);
        let (tr, _) = ui.allocate_exact_size(vec2(w, 22.0), Sense::hover());
        texte(
            ui,
            tr.left_center(),
            Align2::LEFT_CENTER,
            t(l, "By type"),
            demi(15.0),
            TITRE,
        );
        ui.add_space(10.0);
        let total = s.categories.values().map(|c| c.octets).sum::<u64>().max(1);
        let mut cats: Vec<_> = s.categories.iter().filter(|c| c.1.fichiers > 0).collect();
        cats.sort_by_key(|c| std::cmp::Reverse(c.1.octets));
        let k = anim::impulsion(ui.ctx(), egui::Id::unique("stats_types"), true, 0.7, true)
            .map_or(1.0, anim::sortie_cubique);
        for (i, (cat, c)) in cats.iter().enumerate() {
            let rang = apres::CATEGORIES
                .iter()
                .position(|x| x == *cat)
                .unwrap_or(0);
            let couleur = teinte(rang as f32 / (apres::CATEGORIES.len() - 1) as f32);
            let frac = c.octets as f32 / total as f32;
            let pct = match (frac * 100.0).round() as u32 {
                0 => "< 1".to_string(),
                p => p.to_string(),
            };
            let pct = if l == Lang::Fr {
                format!("{pct} %")
            } else {
                format!("{pct}%")
            };
            if i > 0 {
                ui.add_space(10.0);
            }
            let (r, _) = ui.allocate_exact_size(vec2(w, 20.0), Sense::hover());
            orbe(
                ui.painter(),
                pos2(r.left() + 6.0, r.center().y),
                5.5,
                gel_de(couleur),
            );
            texte(
                ui,
                pos2(r.left() + 20.0, r.center().y),
                Align2::LEFT_CENTER,
                t(l, cat.nom()),
                moyen(13.5),
                TEXTE,
            );
            let pw = texte(
                ui,
                r.right_center(),
                Align2::RIGHT_CENTER,
                &pct,
                demi(14.0),
                TEXTE,
            );
            let n = c.fichiers as usize;
            texte(
                ui,
                r.right_center() - vec2(pw + 14.0, 0.0),
                Align2::RIGHT_CENTER,
                &format!("{} · {n} {}", octets(c.octets), compte(l, n, "files")),
                regulier(12.5),
                TEXTE3,
            );
            ui.add_space(4.0);
            let (b, _) = ui.allocate_exact_size(vec2(w, 12.0), Sense::hover());
            jauge(ui.painter(), b, frac * k, couleur, false);
        }
    });
}
