// 0.2.19, « Télécharger en CBZ » de bout en bout : vraie extension (Chromium) + vraie appli
// (cible debug, Xvfb :95) + site local de 17 images dans le désordre, logos et autres liens.
// Un seul .cbz, 17 pages dans l'ordre, octets identiques, aucune image restante ; image en 404
// puis « Réessayer » ; appli tuée au milieu puis relancée ; appli trop ancienne ; sans extension.
// Usage : NODE_PATH=~/df/node_modules node tests/extension/cbz.cjs [dossier de captures]
// Demande Xvfb, xdotool et import (ImageMagick). Rien ne sort de 127.0.0.1 / localhost.
"use strict";
const { chromium } = require("playwright");
const { spawn, execFileSync } = require("child_process");
const crypto = require("crypto");
const fs = require("fs");
const os = require("os");
const path = require("path");
const http = require("http");

const ROOT = path.join(__dirname, "..", "..");
const SRC = path.join(ROOT, "extension");
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), "fluxdl-cbz-"));
const CAP = process.argv[2] || path.join(TMP, "cap");
const APP_PORT = 47698;
const OLD_PORT = 47699;
const WEB_PORT = 18997;
const TOKEN = "00112233445566778899aabbccddeeff";
const DISPLAY = ":95";
let failures = 0;
const check = (name, ok, detail) => {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${detail ? " — " + detail : ""}`);
  if (!ok) failures++;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(f, ms = 30000) {
  const end = Date.now() + ms;
  for (;;) {
    const v = await f();
    if (v || Date.now() > end) return v;
    await sleep(150);
  }
}

// ---- Site : images distinctes (tailles variées), lentes à la demande, une absente à la demande ----
const image = (n) => {
  const b = crypto.createHash("sha256").update("page" + n).digest();
  return Buffer.concat([Buffer.from([0xff, 0xd8, 0xff, 0xe0]), ...Array(200 + n * 40).fill(b)]);
};
const ORDER = [9, 4, 7, 15, 12, 16, 3, 13, 1, 2, 14, 11, 17, 10, 6, 5, 8];
let delay = 0;
let missing = 0;
const asked = [];
const PAGE = `<!doctype html><meta charset="utf-8"><title>Tome 1 : l'arrivée / lecture</title>
<img src="/img/logo.png" alt="Logo"> <img src="/img/banniere.jpg" alt="Bannière">
<p><a href="/files/notes.zip">Archive</a> <a href="/about.html">À propos</a> <a href="/files/film.mkv">Film</a></p>
${ORDER.map((n) => `<p><a href="/scans/chapitre-${n}.jpg">Page ${n}</a></p>`).join("\n")}
<img src="/vue?scan=1" alt="Aperçu">`;
function site() {
  return http
    .createServer(async (req, res) => {
      const m = /^\/scans\/chapitre-(\d+)\.jpg$/.exec(req.url);
      if (!m) {
        res.writeHead(200, { "Content-Type": "text/html; charset=utf-8", "Set-Cookie": "SID=x; Path=/" });
        return res.end(req.url === "/page.html" ? PAGE : "<!doctype html><title>x</title>");
      }
      asked.push({ n: +m[1], referer: req.headers.referer });
      await sleep(delay);
      if (+m[1] === missing) return res.writeHead(404, { "Content-Type": "text/plain" }).end("non");
      const b = image(+m[1]);
      res.writeHead(200, { "Content-Type": "image/jpeg", "Content-Length": b.length }).end(b);
    })
    .listen(WEB_PORT, "127.0.0.1");
}
// Appli 0.2.18 : ignore `cbz` ; rien ne doit lui être envoyé
const oldGot = [];
function oldApp() {
  return http
    .createServer((req, res) => {
      const cors = { "Access-Control-Allow-Origin": req.headers.origin || "*", "Access-Control-Allow-Headers": "content-type,x-fluxdl-token" };
      if (req.method === "OPTIONS") return res.writeHead(204, cors).end();
      if (req.url !== "/ping") oldGot.push(req.url);
      res.writeHead(200, cors).end(JSON.stringify({ app: "fluxdl", version: "0.2.18", status: "received" }));
    })
    .listen(OLD_PORT, "127.0.0.1");
}

// ---- Appli ----
const cfg = path.join(TMP, "cfg");
const dl = path.join(TMP, "dl");
let app;
const env = { ...process.env, DISPLAY, XDG_CONFIG_HOME: cfg };
const xdo = (...a) => execFileSync("xdotool", a, { env }).toString().trim();
async function startApp() {
  app = spawn(path.join(ROOT, "target", "debug", "fluxdl"), [], { env, stdio: "ignore" });
  await until(() => {
    try {
      app.wid = xdo("search", "--name", "^fluxdl$").split("\n").pop();
      return app.wid;
    } catch {
      return false;
    }
  });
  xdo("windowmove", app.wid, "0", "0");
  xdo("windowsize", app.wid, "1180", "760");
  await until(async () => (await fetch(`http://127.0.0.1:${APP_PORT}/ping`).then(() => true, () => false)));
}
async function killApp(signal) {
  const gone = new Promise((r) => app.once("exit", r));
  app.kill(signal);
  await gone;
}
async function click(x, y) {
  xdo("mousemove", String(x), String(y));
  await sleep(300);
  xdo("click", "1");
}
async function shot(name) {
  xdo("mousemove", "1100", "740");
  await sleep(1200);
  execFileSync("import", ["-window", app.wid, path.join(CAP, name + ".png")], { env });
}
const files = (d = dl) => fs.readdirSync(d, { recursive: true }).map(String).sort();
const queue = () => {
  try {
    return JSON.parse(fs.readFileSync(path.join(cfg, "fluxdl", "queue.json"), "utf8"));
  } catch {
    return [];
  }
};
function cbzPages(f) {
  const py = "import zipfile,hashlib,sys,json;z=zipfile.ZipFile(sys.argv[1]);print(json.dumps([[i.filename,hashlib.sha256(z.read(i)).hexdigest()] for i in z.infolist()]))";
  return JSON.parse(execFileSync("python3", ["-I", "-c", py, f]).toString());
}
function checkCbz(name, f, pages) {
  const got = cbzPages(f);
  const want = pages.map((n, i) => [String(i + 1).padStart(3, "0") + ".jpg", crypto.createHash("sha256").update(image(n)).digest("hex")]);
  check(`${name} : ${pages.length} pages dans l'ordre, octets identiques`, JSON.stringify(got) === JSON.stringify(want), got.map((x) => x[0]).join(" "));
}
// Icônes d'une carte en échec : Réessayer (2e carte), Créer sans ces pages (3e carte)
const RETRY = [641, 356];
const SANS = [673, 450];
const ALL = Array.from({ length: 17 }, (_, i) => i + 1);

(async () => {
  fs.mkdirSync(CAP, { recursive: true });
  fs.mkdirSync(path.join(cfg, "fluxdl"), { recursive: true });
  fs.mkdirSync(dl);
  fs.writeFileSync(path.join(dl, "0001.jpg"), "à garder");
  fs.writeFileSync(
    path.join(cfg, "fluxdl", "settings.json"),
    JSON.stringify({ lang: "Fr", port: APP_PORT, token: TOKEN, folder: dl, clipboard_watch: false, extension_asked: true, tour_seen: true, sort_by_type: true, start_menu: false })
  );
  const xvfb = spawn("Xvfb", [DISPLAY, "-screen", "0", "1280x860x24", "-nolisten", "tcp"], { stdio: "ignore" });
  await sleep(1000);
  const web = site();
  const old = oldApp();
  const ext = path.join(TMP, "ext");
  fs.cpSync(SRC, ext, { recursive: true, filter: (p) => !p.includes(`${path.sep}dist`) });
  const m = JSON.parse(fs.readFileSync(path.join(ext, "manifest.json"), "utf8"));
  m.permissions.push("cookies"); // pas de dialogue de permission en headless
  m.host_permissions.push("<all_urls>");
  fs.writeFileSync(path.join(ext, "manifest.json"), JSON.stringify(m));

  // Liste des extensions acceptées : la même que l'appli
  const rs = /pub const EXTENSIONS[^=]*= \[([^\]]*)\]/.exec(fs.readFileSync(path.join(ROOT, "src", "cbz.rs"), "utf8"))[1];
  const js = /const CBZ_EXTS = "([^"]*)"/.exec(fs.readFileSync(path.join(SRC, "picker.js"), "utf8"))[1];
  check("extensions du .cbz = src/cbz.rs", js === [...rs.matchAll(/"(\w+)"/g)].map((x) => x[1]).join(","), js);

  const ctx = await chromium.launchPersistentContext(path.join(TMP, "profil"), {
    channel: "chromium",
    headless: true,
    viewport: { width: 900, height: 900 },
    locale: "fr-FR",
    args: [`--disable-extensions-except=${ext}`, `--load-extension=${ext}`, "--lang=fr"],
  });
  let [sw] = ctx.serviceWorkers();
  if (!sw) sw = await ctx.waitForEvent("serviceworker");
  const setPort = (p) => sw.evaluate(([t, port]) => chrome.storage.local.set({ token: t, port, sendCookies: true }), [TOKEN, p]);
  await setPort(APP_PORT);
  // Appli lancée après : l'extension a déjà son jeton, pas de demande d'appairage par-dessus
  await sleep(1500);
  await startApp();
  const base = `http://localhost:${WEB_PORT}`;
  const page = await ctx.newPage();
  await page.goto(`${base}/page.html`);
  await page.waitForTimeout(500);
  const pick = async () => {
    const wait = ctx.waitForEvent("page");
    await sw.evaluate(async (b) => {
      const [tab] = await chrome.tabs.query({ url: b + "/page.html" });
      await openPicker(tab, false, 0);
    }, base);
    const p = await wait;
    await p.waitForSelector("#list li");
    await p.setViewportSize({ width: 860, height: 900 });
    return p;
  };
  const send = async (p, name) => {
    await p.locator("#filter").fill("chapitre-");
    await p.locator("#all").click();
    await p.locator("#cbzName").fill(name);
    await p.locator("#sendCbz").click();
    await p.waitForFunction(() => document.getElementById("msg").textContent.length > 0);
    return p.locator("#msg").textContent();
  };

  // ---- 1. Page de liens ----
  const pk = await pick();
  check("choix : pas de CBZ sans image cochée", !(await pk.locator("#sendCbz").isVisible()));
  await pk.locator("#showAll").check();
  await pk.locator("#all").click();
  // 17 scans + logo + bannière + image sans extension affichée par la page ; ni zip, ni film, ni page
  const label = () => pk.locator("#sendCbz").textContent();
  check("choix : seules les images comptent", (await label()) === "Télécharger en CBZ (20)", await label());
  await pk.locator("#none").click();
  await pk.locator("#showAll").uncheck();
  await pk.locator("#filter").fill("chapitre-");
  await pk.locator("#all").click();
  check("choix : filtre + Tout cocher → 17", (await label()) === "Télécharger en CBZ (17)", await label());
  check("choix : nom proposé = titre nettoyé", (await pk.locator("#cbzName").inputValue()) === "Tome 1 l'arrivée lecture", await pk.locator("#cbzName").inputValue());
  await pk.screenshot({ path: path.join(CAP, "liens_cbz_fr.png") });

  // ---- 2. Un seul .cbz ----
  delay = 900;
  const said = await send(pk, "../Tome 1");
  check("envoi : message", said.startsWith("17 image(s) envoyée(s)"), said);
  await pk.screenshot({ path: path.join(CAP, "liens_envoye_fr.png") });
  await until(() => files().filter((f) => f.endsWith(".jpg")).length > 6);
  await click(500, 290);
  await shot("groupe_en_cours_fr");
  const t1 = path.join(dl, "_Tome 1.cbz");
  await until(() => fs.existsSync(t1) && files().length === 2);
  check("un seul .cbz, aucune image restante, fichier voisin intact", JSON.stringify(files()) === JSON.stringify(["0001.jpg", "_Tome 1.cbz"]), files().join(" | "));
  checkCbz("Tome 1", t1, ALL);
  check("référent envoyé", new Set(asked.map((a) => a.n)).size === 17 && asked.every((a) => a.referer === `${base}/page.html`), `${asked.length} ${asked[0]?.referer}`);
  await until(() => queue()[0]?.status === "Done");
  check("une seule entrée dans la file", queue().length === 1 && queue()[0].status === "Done");
  await shot("groupe_fini_fr");
  await pk.close();

  // ---- 3. Une image en 404, puis elle revient ----
  delay = 0;
  missing = 5;
  const p2 = await pick();
  await send(p2, "Tome 2");
  await p2.close();
  const last = () => queue().at(-1);
  await until(() => last().status.Failed);
  check("404 : échec dit, pas de .cbz", !!last().status.Failed && !fs.existsSync(path.join(dl, "Tome 2.cbz")), JSON.stringify(last().kind.Cbz.manque));
  check("404 : 16 images gardées", files().filter((f) => f.includes("Tome 2")).length === 17, files().length);
  await click(500, 384);
  await shot("groupe_echec_fr");
  missing = 0;
  // « Réessayer » : 1re icône de la 2e carte
  await click(RETRY[0], RETRY[1]);
  await until(() => fs.existsSync(path.join(dl, "Tome 2.cbz")) && last().status === "Done");
  checkCbz("404 puis Réessayer", path.join(dl, "Tome 2.cbz"), ALL);

  // ---- 4. « Créer sans ces pages » ----
  missing = 5;
  const p3 = await pick();
  await send(p3, "Tome 3");
  await p3.close();
  await until(() => last().status.Failed);
  await click(SANS[0], SANS[1]);
  await until(() => fs.existsSync(path.join(dl, "Tome 3.cbz")) && last().status === "Done");
  checkCbz("sans la page 5", path.join(dl, "Tome 3.cbz"), ALL.filter((n) => n !== 5));
  check("sans la page 5 : l'entrée le dit encore", last().kind.Cbz.manque[0]?.[0] === 4);
  await click(500, 478);
  await shot("groupe_sans_page_fr");
  missing = 0;

  // ---- 5. Appli tuée au milieu, relancée ----
  delay = 900;
  const p4 = await pick();
  await send(p4, "Tome 4");
  await p4.close();
  const mine = () => files().filter((f) => f.startsWith("Tome 4") && f.endsWith(".jpg")).length;
  await until(() => mine() >= 5);
  await killApp("SIGKILL");
  const before = mine();
  asked.length = 0;
  check("tuée au milieu : pas de .cbz", before >= 5 && before < 17 && !fs.existsSync(path.join(dl, "Tome 4.cbz")), String(before));
  await startApp();
  await until(() => fs.existsSync(path.join(dl, "Tome 4.cbz")) && last().status === "Done");
  checkCbz("relancée", path.join(dl, "Tome 4.cbz"), ALL);
  check("relancée : seules les images manquantes redemandées", new Set(asked.map((a) => a.n)).size === 17 - before, `${asked.length} pour ${17 - before}`);
  check("rien d'autre dans le dossier", JSON.stringify(files()) === JSON.stringify(["0001.jpg", "Tome 2.cbz", "Tome 3.cbz", "Tome 4.cbz", "_Tome 1.cbz"]), files().join(" | "));

  // ---- 6. Appli trop ancienne : rien n'est envoyé, et c'est dit ----
  await setPort(OLD_PORT);
  const p5 = await pick();
  const refus = await send(p5, "Tome 5");
  check("appli 0.2.18 : « mets fluxdl à jour », rien envoyé", refus.startsWith("Mets fluxdl à jour") && oldGot.length === 0, refus);
  await p5.screenshot({ path: path.join(CAP, "liens_appli_ancienne_fr.png") });

  await ctx.close();
  await killApp("SIGTERM");
  web.close();
  old.close();
  xvfb.kill();
  console.log(failures ? `${failures} échec(s)` : "tout est vert");
  console.log(`captures : ${CAP}`);
  if (!failures) fs.rmSync(TMP, { recursive: true, force: true, maxRetries: 3 });
  process.exit(failures ? 1 : 0);
})().catch((e) => {
  console.error(e);
  app?.kill("SIGKILL");
  try {
    execFileSync("sh", ["-c", `pkill -f "Xvfb ${DISPLAY} -screen 0 1280x860x2[4]"`]);
  } catch {
    // déjà arrêté
  }
  process.exit(1);
});
