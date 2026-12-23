#!/usr/bin/env python3
"""Give the agent real tasks on this Mac and check what they really did.

    scripts/build-desktop.sh --features bench
    scripts/banc/banc.py web            # one group
    scripts/banc/banc.py repas,calcul   # some tasks
    scripts/banc/banc.py --list

It takes the mouse and keyboard, uses the configured model (billed), and only
touches local pages, a folder of its own in the home folder, Calculator and TextEdit. It stops as
soon as the user takes over.
"""
import http.server, json, os, pathlib, queue, re, shutil, socket, subprocess, sys, tempfile, threading, time
import urllib.parse

ICI = pathlib.Path(__file__).resolve().parent
RACINE = ICI.parent.parent


def port_libre():
    """Another program may hold any port picked in advance."""
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


PORT = port_libre()
SITE = f"http://127.0.0.1:{PORT}"
DOSSIER = pathlib.Path.home() / "Banc GlideAct"
# $ per million tokens: fresh input, cached input, output (Claude Sonnet 5.5).
# None: the one in the settings.
MODELE = os.environ.get("BANC_MODELE")
# Dollars per million tokens: input, read from the cache, output.
PRIX = (0.1, 0.01, 0.5) if "haiku" in (MODELE or "") else (2, 0.1, 10)

etat = {}
DEBUT = time.time()


class Site(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a):
        super().__init__(*a, directory=str(ICI / "pages"))

    def do_POST(self):
        etat.update(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        self.send_response(204)
        self.end_headers()

    def end_headers(self):
        self.send_header("Cache-Control", "no-store")
        super().end_headers()

    def log_message(self, *a):
        pass


def sh(*cmd):
    return subprocess.run(cmd, capture_output=True, text=True).stdout.strip()


def tourne(app):
    return subprocess.run(["pgrep", "-x", app], capture_output=True).returncode == 0


def page(nom):
    def pose():
        sh("open", f"{SITE}/{nom}.html")
        return f"Banc {nom}" if nom != "taches" else "Banc tâches"
    return pose


def dossier(*fichiers):
    def pose():
        # Only ever its own folder.
        shutil.rmtree(DOSSIER, ignore_errors=True)
        DOSSIER.mkdir(parents=True)
        for f in fichiers:
            (DOSSIER / f).write_text(f"contenu de {f}\n")
        sh("open", str(DOSSIER))
        return DOSSIER.name
    return pose


def vu(r, motif):
    return re.search(motif, r["ecran"]["text"], re.I)


def dit(r, motif):
    return re.search(motif, r["resume"], re.I)


# name: (group, setup, what is said, check, options)
# What is said: one request, or a list of requests one after the other. A
# request given as a list of (seconds, words) is spoken live.
def bon_tacos():
    p = etat.get("panier") or {}
    return (p.get("resto") == "O'Tacos (Montévrain)" and p["plat"] == "Otacos L à composer"
            and p["viandes"] == {"Cordon bleu": 1, "Tenders": 1} and p["sauces"] == {"Burger": 1})


TACHES = {
    "defile": ("web", page("aide"), "fais défiler vers le bas", lambda r: etat.get("y", 0) > 100, {}),
    "encore": ("web", page("aide"), ["descends un peu", "encore"], lambda r: etat.get("y", 0) > 300, {}),
    "clic": ("web", page("taches"), "clique sur exporter", lambda r: etat == {"export": 1}, {}),
    "aide": ("web", page("aide"), "c'est quoi le délai pour être remboursé ?", lambda r: dit(r, "17"), {}),
    "casque": ("web", page("casques"), "choisis le casque le moins cher qui a au moins 4 étoiles", lambda r: etat.get("choisi") == "Cirrus", {}),
    "urgent": ("web", page("taches"), "coche toutes les tâches urgentes", lambda r: sorted(etat.get("cochees", [])) == ["Appeler le plombier", "Payer le loyer", "Rendre le dossier"], {}),
    "volume": ("web", page("taches"), "mets le volume à 70", lambda r: etat.get("volume") == 70, {}),
    "lente": ("web", page("lente"), "ajoute le burger double au panier", lambda r: etat.get("panier") == ["Burger double"] and etat.get("clics") == 1, {}),
    "ajout": ("web", page("taches"), "ajoute une tâche acheter du café", lambda r: "café" in etat.get("nouvelle", ""), {}),
    "montre": ("web", page("taches"), "où est le bouton pour partager ?", lambda r: r["marques"] and "partage" not in etat, {}),
    "formulaire": ("long", page("formulaire"),
                   "remplis le formulaire au nom de Martin Durand, mail test@example.com, le 15 janvier 2027, en Belgique, livraison express, créneau du soir, accepte les conditions et valide",
                   lambda r: etat.get("envoye") == {"nom": "Martin Durand", "mail": "test@example.com", "date": "2027-01-15", "pays": "Belgique", "livraison": "express", "creneau": "Soir", "cgu": True},
                   {"confirme": True}),
    "repas": ("long", page("repas"), "mets dans le panier un rouleau L avec tenders, cordon bleu et sauce burger",
              lambda r: (p := etat.get("panier")) and p["plat"] == "Rouleau L à composer" and sorted(p["Viandes"]) == ["Cordon bleu", "Tenders"] and p["Sauces"] == ["Burger"], {"confirme": True}),
    # Said and heard as in a real order: the names come out wrong.
    "tacos": ("tacos", page("tacos"), ["prends-moi chez Otakos à Monteverin un tacos elle, cordon bleu, tunders, sauce burger"],
              lambda r: bon_tacos(), {"confirme": True, "limite": 90}),
    "tacosvoix": ("tacos", page("tacos"), [
        [(0, "Je vais commander"), (0.9, "Je vais commander un tacos rapidement.")],
        [(0, "Otakos"), (1.2, "Otakos, celui de Monteverin, Tacos L, Cordon Bleu"), (1.0, "Otakos, celui de Monteverin, Tacos L, Cordon Bleu, Tunders, Sauce Burger.")]],
        lambda r: bon_tacos(), {"confirme": True, "limite": 90, "reponse": [[("restaurant.*taille", "Otakos, celui de Monteverin, le L"), ("taille|\\bXL\\b", "le L"), ("prot|sauce|viande", "cordon bleu, tenders, sauce burger"), ("", "Otakos, celui de Monteverin")], "je te l'ai déjà dit"]}),
    "corrige": ("tacos", page("tacos"), [
        "ouvre le Otacos M à composer du O'Tacos de Montévrain",
        "non t'as pris un M là, je veux un L, cordon bleu tenders sauce burger, et ajoute-le"],
        lambda r: bon_tacos(), {"confirme": True, "limite": 90}),
    "calcul": ("mac", None, "ouvre la calculatrice et calcule 347 fois 29", lambda r: vu(r, r"10[\s.,\u202f\u00a0]?063") or dit(r, r"10[\s.,\u202f\u00a0]?063"), {}),
    "heure": ("mac", None, "on est quel jour aujourd'hui ?", lambda r: dit(r, str(time.localtime().tm_mday)), {}),
    "reglages": ("mac", None, "ouvre les réglages du son", lambda r: re.search("son|sound", r["ecran"]["title"] or "", re.I), {}),
    "dossier": ("mac", dossier("facture-mars.pdf", "facture-avril.pdf", "notes.txt", "photo.jpg"),
                "crée un dossier Factures ici et mets les deux PDF dedans",
                lambda r: sorted(p.name for p in (DOSSIER / "Factures").glob("*")) == ["facture-avril.pdf", "facture-mars.pdf"] and (DOSSIER / "notes.txt").exists(), {"confirme": True}),
    "renomme": ("mac", dossier("brouillon.txt", "autre.txt"), "renomme brouillon en version finale",
                lambda r: any(p.stem.lower() == "version finale" for p in DOSSIER.iterdir()) and (DOSSIER / "autre.txt").exists(), {}),
    "note": ("mac", dossier(), "écris une liste de courses avec du lait, des œufs et du pain dans TextEdit",
             lambda r: vu(r, "lait") and vu(r, "(œ|oe)ufs") and vu(r, "pain"), {}),
    "copie": ("long", page("casques"), "note le numéro de commande de cette page dans un nouveau document TextEdit",
              lambda r: r["ecran"]["app"] == "TextEdit" and vu(r, "CMD-48213"), {}),
    "direct": ("voix", None, [[(0, "Ouvre la calculatrice"), (1.2, "Ouvre la calculatrice et fais"), (0.8, "Ouvre la calculatrice et fais 12 plus 30.")]],
               lambda r: vu(r, r"\b42\b") or dit(r, r"\b42\b"), {}),
    "reprise": ("voix", page("taches"), [[(0, "Clique sur partager"), (0.5, "Clique sur partager euh non"), (0.7, "Clique sur partager euh non sur exporter.")]],
                lambda r: etat.get("export") == 1 and "partage" not in etat, {}),
    "bavardage": ("voix", page("taches"), [[(0, "Ouais mais moi"), (0.8, "Ouais mais moi je lui ai dit"), (0.9, "Ouais mais moi je lui ai dit que demain"), (0.9, "Ouais mais moi je lui ai dit que demain je pouvais pas venir.")]],
                  lambda r: not etat and not r["actions"], {}),
}


class App:
    def __init__(self, log):
        self.log = log
        self.p = subprocess.Popen([os.environ.get("BANC_APP", str(RACINE / "target/debug/glideact")), "--bench", str(log)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.q = queue.Queue()
        threading.Thread(target=self._lit, daemon=True).start()
        self.attend("ready", 30)

    def _lit(self):
        for l in self.p.stdout:
            self.q.put(json.loads(l))
        self.q.put({"type": "gone"})

    def dit(self, **k):
        self.p.stdin.write(json.dumps(k) + "\n")
        self.p.stdin.flush()

    def lit(self, t):
        e = self.q.get(timeout=max(t, 0.01))
        if e["type"] == "gone":
            raise SystemExit("the app stopped")
        return e

    def attend(self, type_, t=10):
        fin = time.time() + t
        while True:
            e = self.lit(fin - time.time())
            if e["type"] == type_:
                return e

    def ecran(self):
        self.dit(cmd="observe")
        return self.attend("screen")


def usage(log, depuis):
    n = [0, 0, 0]
    with open(log) as f:
        f.seek(depuis)
        for l in f:
            m = re.search(r"input=(\d+).*?cached=(\d+).*?output=(\d+)", l)
            if m:
                n = [a + int(b) for a, b in zip(n, m.groups())]
    return n


def demande(app, quoi, opt, limite, r, reponse="comme tu veux"):
    """One request, to its end. Returns the seconds from the last word."""
    parole = not isinstance(quoi, str)
    suite = [(d, t) for d, t in quoi] if parole else []
    dernier = time.time()
    if parole:
        app.dit(cmd="start", goal=suite.pop(0)[1], listening=True)
        prochain = dernier + suite[0][0]
    else:
        app.dit(cmd="start", goal=quoi)
    fin = time.time() + limite
    while True:
        if suite and time.time() >= prochain:
            _, mots = suite.pop(0)
            app.dit(cmd="user", command={"type": "speech", "text": mots, "done": not suite})
            dernier = time.time()
            if suite:
                prochain = dernier + suite[0][0]
        if time.time() > fin:
            app.dit(cmd="user", command={"type": "stop"})
            r["erreur"] = "too long"
            fin = time.time() + 10
        try:
            e = app.lit(min(prochain - time.time(), 0.5) if suite else 0.5)
        except queue.Empty:
            continue
        t = e["type"]
        if t == "action":
            r["actions"].append(e["description"])
            r["voies"].append(e["route"])
            r.setdefault("premiere", time.time() - dernier)
        elif t == "action_failed":
            r["rates"].append(f'{e["description"]}: {e["error"]}')
        elif t == "point_out":
            r["marques"].append(e["mark"])
        elif t == "metrics":
            r["mesures"].append(e["metrics"])
        elif t == "confirmation_required":
            r["confirmations"].append(e["description"])
            app.dit(cmd="user", command={"type": "confirm", "request_id": e["request_id"], "approved": opt.get("confirme", False) and not e.get("purchase", True)})
        elif t == "question":
            r["questions"].append(e["question"])
            # A list: what is answered depends on what is asked.
            texte = reponse if isinstance(reponse, str) else next(t for m, t in reponse if re.search(m, e["question"], re.I))
            app.dit(cmd="user", command={"type": "answer", "text": texte})
        elif t == "paused":
            app.dit(cmd="user", command={"type": "stop"})
            raise KeyboardInterrupt(e["reason"])
        elif t == "finished":
            r["resume"] = e["summary"]
        elif t == "failed":
            r["erreur"] = e["error"]
        elif t == "ended":
            return time.time() - dernier


def ferme(app):
    """Close the bench's own tabs, and only them."""
    for _ in range(6):
        app.dit(cmd="press", title="Banc ", keys=["cmd", "w"])
        if not app.attend("pressed")["done"]:
            return
        time.sleep(0.4)


def passe(app, nom):
    groupe, pose, dits, verifie, opt = TACHES[nom]
    etat.clear()
    app.dit(cmd="reset", model=MODELE)
    app.attend("ready")
    titre = pose() if pose else None
    if titre:
        for _ in range(40):
            if (app.ecran()["title"] or "").startswith(titre):
                break
            time.sleep(0.15)
        else:
            return {"nom": nom, "ok": False, "erreur": "setup never came to the front"}
        time.sleep(0.4)
        etat.clear()
    r = {"nom": nom, "actions": [], "voies": [], "rates": [], "marques": [], "mesures": [], "confirmations": [], "questions": [], "resume": "", "erreur": ""}
    depuis = app.log.stat().st_size
    dits = [dits] if isinstance(dits, str) else dits
    # What the user answers to a question, request by request.
    reponses = opt.get("reponse", ["comme tu veux"] * len(dits))
    r["s"] = sum(demande(app, d, opt, opt.get("limite", 60), r, a) for d, a in zip(dits, reponses, strict=True))
    time.sleep(0.35)
    r["ecran"] = app.ecran()
    r["ok"] = bool(verifie(r)) and not r["erreur"]
    r["etat"] = dict(etat)
    r["jetons"] = usage(app.log, depuis)
    if titre == DOSSIER.name:
        sh("open", str(DOSSIER))
        time.sleep(0.4)
    if titre:
        ferme(app)
    return r


def montre(r):
    cout = sum(n * p for n, p in zip(r.get("jetons", (0, 0, 0)), PRIX)) / 1e6
    pas = len(r.get("mesures", []))
    prem = f'{r["premiere"]:.1f}' if "premiere" in r else "-"
    print(f'{"ok   " if r["ok"] else "ÉCHEC"} {r["nom"]:<11} {r.get("s", 0):5.1f} s  1re action {prem:>4} s  {pas:2} étapes  {cout * 100:4.1f} c  {r.get("resume", "")!r}')
    for k in ("erreur", "questions", "confirmations", "rates"):
        if r.get(k):
            print(f"        {k}: {r[k]}")
    if not r["ok"]:
        print(f'        actions: {r.get("actions")}\n        etat: {r.get("etat")}\n        écran: {(r.get("ecran") or {}).get("app")} / {(r.get("ecran") or {}).get("title")}')
    sys.stdout.flush()
    return cout


ESSAIS = re.compile(r"(CMD-48213)?\s*((Liste de )?courses\s*:?)?([\s\-•*◦,]*(du |des |de )?(lait|œufs|oeufs|pain))*\s*", re.I)


def brouillons(app):
    """Close and delete the drafts the tasks left in TextEdit, which macOS
    keeps in iCloud and opens again. Only those: nothing else in their text."""
    sh("open", "-a", "TextEdit")
    time.sleep(1)
    for _ in range(8):
        e = app.ecran()
        zone = next((l for l in e["elements"] if l["role"] == "textarea"), None)
        texte = (zone or {}).get("value") or ""
        if e["app"] != "TextEdit" or not e["title"] or not zone or not ESSAIS.fullmatch(texte):
            print("laissé ouvert :", e["app"], e["title"], repr(texte[:60])) if e["app"] == "TextEdit" and zone else None
            return
        app.dit(cmd="press", title=e["title"], keys=["cmd", "w"])
        app.attend("pressed")
        time.sleep(0.8)
        # A draft that TextEdit named by itself is a file of this run.
        ou = re.search(r"^page: file://(\S+/com~apple~TextEdit/Documents/\S+\.rtf)$", e["text"], re.M)
        fichier = ou and pathlib.Path(urllib.parse.unquote(ou[1]))
        d = app.ecran()
        question = d["app"] == "TextEdit" and any(l["role"] == "button" and l.get("name") in ("Supprimer", "Delete") for l in d["elements"])
        if not question and d["title"] != e["title"] and fichier and fichier.exists() and fichier.stat().st_birthtime > DEBUT:
            fichier.unlink()
        if question and not d["title"]:
            app.dit(cmd="press", title="", keys=["cmd", "delete"])
            app.attend("pressed")
            time.sleep(0.8)


def inactif():
    """Seconds since the mouse or the keyboard was last touched."""
    o = subprocess.run(["ioreg", "-c", "IOHIDSystem", "-r", "-k", "HIDIdleTime", "-d", "1"], capture_output=True, text=True).stdout
    m = re.search(r'"HIDIdleTime" = (\d+)', o)
    return int(m[1]) / 1e9 if m else 0


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    if "--list" in sys.argv or not args:
        for n, (g, _, d, _, _) in TACHES.items():
            print(f"{g:<6}{n:<12}{d if isinstance(d, str) else d[-1] if isinstance(d[-1], str) else d[-1][-1][1]}")
        return
    voulu = args[0].split(",")
    noms = [n for n, t in TACHES.items() if n in voulu or t[0] in voulu or "tout" in voulu]
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Site)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    sortie = pathlib.Path(os.environ.get("BANC_SORTIE") or tempfile.mkdtemp(prefix="banc-"))
    sortie.mkdir(parents=True, exist_ok=True)
    avant = {a: tourne(a) for a in ("TextEdit", "Calculator", "System Settings")}
    muet = "BANC_SILENCE" in os.environ
    son = lambda: muet or subprocess.run(["afplay", "/System/Library/Sounds/Glass.aiff"])
    fin = time.time() + int(os.environ.get("BANC_PATIENCE", 120))
    while inactif() < 45:
        if time.time() > fin:
            raise SystemExit("quelqu'un se sert du Mac : à relancer plus tard")
        time.sleep(2)
    son()
    app, total, tous = App(sortie / "agent.log"), 0, []
    try:
        for n in noms:
            r = passe(app, n)
            tous.append(r)
            total += montre(r)
    except KeyboardInterrupt as e:
        print("arrêté :", e or "clavier")
    finally:
        if not avant["TextEdit"]:
            brouillons(app)
        app.p.stdin.close()
        # Only what was not open before.
        for a, la in avant.items():
            if not la and tourne(a):
                sh("pkill", "-x", a)
        shutil.rmtree(DOSSIER, ignore_errors=True)
        son()
    with open(sortie / "resultats.jsonl", "a") as f:
        for r in tous:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")
    bons = [r for r in tous if r["ok"]]
    print(f'{len(bons)}/{len(tous)} réussies, {total:.2f} $, détail dans {sortie}')


if __name__ == "__main__":
    main()
