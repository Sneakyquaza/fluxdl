// Extension 0.2.17, mise à jour seule : l'appli réécrit le dossier de l'extension, l'extension
// voit une version plus récente au ping et se recharge (runtime.reload), une fois par version.
// 1. Logique (vm, faux navigateur) : common.js + sites.js + background.js réels.
// 2. Bout à bout : Chromium Playwright (headless) charge une copie non empaquetée, fausse appli.
// Usage : NODE_PATH=~/df/node_modules node tests/extension/update.cjs [dossier de captures]
// Rien ne sort de 127.0.0.1.
"use strict";
const { chromium } = require("playwright");
const fs = require("fs");
const os = require("os");
const path = require("path");
const http = require("http");
const vm = require("vm");

const SRC = path.join(__dirname, "..", "..", "extension");
const CAP = process.argv[2];
const APP_PORT = 47615;
const TOKEN = "00112233445566778899aabbccddeeff";
let failures = 0;
const check = (name, ok, detail) => {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${detail ? " — " + detail : ""}`);
  if (!ok) failures++;
};
const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));

// ---- 1. Comparaison des versions ----
function compareTests() {
  const ctx = { globalThis: {}, chrome: {}, URL };
  vm.createContext(ctx);
  vm.runInContext(fs.readFileSync(path.join(SRC, "common.js"), "utf8") + "\nthis.compareVersions = compareVersions; this.reloadDecision = reloadDecision;", ctx);
  const cases = [
    ["0.2.17", "0.2.16", 1],
    ["0.2.10", "0.2.9", 1],
    ["0.2.9", "0.2.10", -1],
    ["1.0", "0.9.99", 1],
    ["0.2.16", "0.2.16", 0],
    ["0.2", "0.2.0", 0],
    ["0.3.0-beta", "0.2.16", 0],
    [undefined, "0.2.16", 0],
    ["", "0.2.16", 0],
  ];
  for (const [a, b, want] of cases) check(`compare ${a} / ${b} → ${want}`, ctx.compareVersions(a, b) === want);
  const d = ctx.reloadDecision;
  check("décision : plus récente → reload", d("0.2.18", "0.2.17", undefined, false) === "reload");
  check("décision : plus récente, occupé → wait", d("0.2.18", "0.2.17", undefined, true) === "wait");
  check("décision : déjà tentée → notice", d("0.2.18", "0.2.17", "0.2.18", false) === "notice");
  check("décision : tentée pour une autre version → reload", d("0.2.19", "0.2.17", "0.2.18", false) === "reload");
  check("décision : même version → none", d("0.2.17", "0.2.17", "0.2.17", false) === "none");
  check("décision : appli plus ancienne → none", d("0.2.16", "0.2.17", undefined, false) === "none");
}

// ---- 2. background.js dans un faux navigateur ----
// Tout appel d'API inconnu répond « rien » ; storage, ping, reload et onglets sont simulés.
function fakeBackground() {
  const state = { mine: "0.2.17", app: "0.2.17", store: { token: TOKEN }, reloads: 0, tabs: [] };
  const stub = () =>
    new Proxy(function () {}, {
      get: (_, k) => (k === "then" ? undefined : stub()),
      apply: () => Promise.resolve(undefined),
    });
  const api = new Proxy(
    {
      runtime: new Proxy(
        {
          getManifest: () => ({ version: state.mine }),
          reload: () => state.reloads++,
          getContexts: async () => state.tabs,
          getURL: (p) => "chrome-extension://x/" + p,
          id: "x",
        },
        { get: (o, k) => (k in o ? o[k] : stub()) }
      ),
      storage: {
        local: {
          get: async (keys) => {
            if (typeof keys === "string") return { [keys]: state.store[keys] };
            return { ...keys, ...state.store };
          },
          set: async (part) => Object.assign(state.store, part),
        },
      },
      permissions: { contains: async () => true },
      alarms: { onAlarm: stub(), get: async () => ({ name: "fluxdl-update" }), create: async () => {} },
    },
    { get: (o, k) => (k in o ? o[k] : stub()) }
  );
  const fetch = async (url) => {
    if (!url.endsWith("/ping")) throw new Error("hors ping");
    return { status: 200, json: async () => ({ app: "fluxdl", version: state.app }) };
  };
  const ctx = { chrome: api, globalThis: {}, URL, fetch, AbortController, setTimeout, clearTimeout, crypto, console };
  vm.createContext(ctx);
  const code = ["common.js", "sites.js", "background.js"].map((f) => fs.readFileSync(path.join(SRC, f), "utf8")).join("\n");
  vm.runInContext(code + "\nthis.checkUpdate = checkUpdate; this.whileSending = whileSending;", ctx);
  return { state, ctx };
}

async function backgroundTests() {
  const { state, ctx } = fakeBackground();
  await sleep(20); // vérification du démarrage
  check("démarrage, même version : pas de rechargement", state.reloads === 0);
  state.app = "0.2.16";
  await ctx.checkUpdate();
  check("appli plus ancienne : pas de rechargement", state.reloads === 0 && !state.store.reloadTried);
  // Envoi en cours : reporté, puis rechargé à la fin de l'envoi
  state.app = "0.2.18";
  let finish;
  const sending = ctx.whileSending(() => new Promise((ok) => (finish = ok)));
  await ctx.checkUpdate();
  check("envoi en cours : reporté", state.reloads === 0 && !state.store.reloadTried);
  finish();
  await sending;
  await sleep(20);
  check("fin de l'envoi : rechargé une fois", state.reloads === 1 && state.store.reloadTried === "0.2.18");
  // Le rechargement n'a rien changé (dossier pas à jour) : plus jamais pour cette version
  await ctx.checkUpdate();
  await ctx.checkUpdate();
  check("déjà tenté : pas de nouveau rechargement", state.reloads === 1);
  check("déjà tenté : avis", ctx.reloadDecision(state.app, state.mine, state.store.reloadTried, false) === "notice");
  // Version suivante : nouvelle tentative ; page de liens ouverte : reporté
  state.app = "0.2.19";
  state.tabs = [{ contextType: "TAB" }];
  await ctx.checkUpdate();
  check("onglet de l'extension ouvert : reporté", state.reloads === 1);
  state.tabs = [];
  await ctx.checkUpdate();
  check("version suivante : rechargé", state.reloads === 2 && state.store.reloadTried === "0.2.19");
}

// ---- 3. Bout à bout : Chromium, dossier réécrit, faux /ping ----
function fakeApp(version) {
  return http
    .createServer((req, res) => {
      const ok = req.headers["x-fluxdl-token"] === TOKEN && req.url === "/ping";
      res.writeHead(ok ? 200 : 401, { "Content-Type": "application/json" });
      res.end(ok ? JSON.stringify({ app: "fluxdl", version: version() }) : "{}");
    })
    .listen(APP_PORT, "127.0.0.1");
}

function setVersion(dir, v) {
  const f = path.join(dir, "manifest.json");
  const m = JSON.parse(fs.readFileSync(f, "utf8"));
  m.version = v;
  fs.writeFileSync(f, JSON.stringify(m, null, 2));
}

async function endToEnd() {
  const ext = fs.mkdtempSync(path.join(os.tmpdir(), "fluxdl-ext-"));
  fs.cpSync(SRC, ext, { recursive: true, filter: (p) => !p.includes(`${path.sep}dist`) });
  setVersion(ext, "0.2.17");
  let appVersion = "0.2.17";
  const app = fakeApp(() => appVersion);
  // Mode développeur actif (comme pour « Charger l'extension non empaquetée ») : sinon Chromium
  // désactive au rechargement une extension non empaquetée (DISABLE_UNSUPPORTED_DEVELOPER_EXTENSION)
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "fluxdl-profil-"));
  fs.mkdirSync(path.join(profile, "Default"));
  fs.writeFileSync(path.join(profile, "Default", "Preferences"), JSON.stringify({ extensions: { ui: { developer_mode: true } } }));
  const ctx = await chromium.launchPersistentContext(profile, {
    channel: "chromium",
    headless: true,
    args: [`--disable-extensions-except=${ext}`, `--load-extension=${ext}`, "--lang=fr"],
  });
  let [sw] = ctx.serviceWorkers();
  if (!sw) sw = await ctx.waitForEvent("serviceworker");
  const extId = new URL(sw.url()).host;
  await sw.evaluate(([port, token]) => chrome.storage.local.set({ port, token }), [APP_PORT, TOKEN]);
  await sw.evaluate(() => checkUpdate());
  check("bout à bout : même version, pas rechargée", (await sw.evaluate(() => chrome.runtime.getManifest().version)) === "0.2.17");
  const alarm = await sw.evaluate(() => chrome.alarms.get("fluxdl-update"));
  check("bout à bout : alarme toutes les 5 min", alarm?.periodInMinutes === 5);

  // L'appli 0.2.18 a réécrit le dossier : l'extension se recharge et annonce 0.2.18
  setVersion(ext, "0.2.18");
  appVersion = "0.2.18";
  const next = ctx.waitForEvent("serviceworker", { timeout: 10000 });
  sw.evaluate(() => checkUpdate()).catch(() => {}); // le service worker s'arrête au rechargement
  sw = await next;
  await sleep(500);
  const v = await sw.evaluate(() => chrome.runtime.getManifest().version);
  check("bout à bout : rechargée depuis le dossier, annonce 0.2.18", v === "0.2.18", v);
  const kept = await sw.evaluate(() => chrome.storage.local.get(["token", "reloadTried"]));
  check("bout à bout : réglages gardés", kept.token === TOKEN && kept.reloadTried === "0.2.18");

  // Appli 0.2.19 mais dossier pas réécrit : un seul essai, puis l'avis dans le popup
  appVersion = "0.2.19";
  const again = ctx.waitForEvent("serviceworker", { timeout: 10000 });
  sw.evaluate(() => checkUpdate()).catch(() => {});
  sw = await again;
  await sleep(1500); // vérification du démarrage du nouveau service worker
  let restarted = false;
  ctx.on("serviceworker", () => (restarted = true));
  await sw.evaluate(() => checkUpdate());
  await sleep(1000);
  const st = await sw.evaluate(async () => [chrome.runtime.getManifest().version, (await chrome.storage.local.get("reloadTried")).reloadTried]);
  check("bout à bout : dossier pas à jour, un seul essai", !restarted && st[0] === "0.2.18" && st[1] === "0.2.19", st.join(" "));
  const popup = await ctx.newPage();
  await popup.goto(`chrome-extension://${extId}/popup.html`);
  await popup.waitForSelector("#updateRow:not([hidden])", { timeout: 5000 }).catch(() => {});
  check("bout à bout : popup, avis « recharge-la »", await popup.locator("#updateRow").isVisible(), await popup.locator("#updateRow .msg").textContent());
  if (CAP) await popup.screenshot({ path: path.join(CAP, "lotM_popup_avis.png") });
  const options = await ctx.newPage();
  await options.goto(`chrome-extension://${extId}/options.html`);
  await options.waitForSelector("#updateCard:not([hidden])", { timeout: 5000 }).catch(() => {});
  check("bout à bout : options, avis", await options.locator("#updateCard").isVisible());
  await ctx.route("https://github.com/**", (r) => r.fulfill({ contentType: "text/html", body: "guide" }));
  const guide = ctx.waitForEvent("page");
  await popup.click("#openGuide");
  const g = await guide;
  await g.waitForLoadState().catch(() => {});
  check("bout à bout : bouton → page du guide", g.url().startsWith("https://github.com/Sneakyquaza/fluxdl#install-from-fluxdl"), g.url());
  await g.close();

  await ctx.close();
  app.close();
}

(async () => {
  compareTests();
  await backgroundTests();
  await endToEnd();
  console.log(failures ? `${failures} échec(s)` : "tout est vert");
  process.exit(failures ? 1 : 0);
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
