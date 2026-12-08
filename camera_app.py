#!/usr/bin/env python3
"""Interface légère pour une caméra de terrain.

Windows : py camera_app.py
Aucune dépendance pip n'est nécessaire pour l'interface et le réseau.
Bluetooth facultatif : py -m pip install bleak
Le direct nécessite VLC ou FFplay installé séparément et accessible via PATH.

Direction visuelle adaptée de Unslop by Damir Sokolovsky, CC BY 4.0.
"""

from __future__ import annotations

# === CONFIGURATION ===
# Valeurs par défaut. Après compilation, les réglages se modifient dans l’onglet Paramètres.
# Les endpoints peuvent être absolus (http://192.168.1.1/...) ou relatifs.
CAMERA_IP = "192.168.1.1"
CMD_LIST_FILES = ""
CMD_DOWNLOAD_BASE = ""
CMD_TAKE_PHOTO = ""
CMD_GET_STATUS = ""
RTSP_URL = "rtsp://192.168.1.1/livestream/12"

# Le BLE est facultatif. Laissez ces champs vides pour utiliser le Wi-Fi directement.
BLE_MAC_ADDRESS = ""
BLE_UUID_SERVICE = ""
BLE_UUID_CHAR = ""
BLE_WAKEUP_HEX = ""

# Pour un endpoint de téléchargement paramétrable, utilisez par exemple :
# CMD_DOWNLOAD_BASE = "http://{CAMERA_IP}/download?file={name}"
# Sans variable {name}, {path}, {id} ou {url}, le nom du fichier est ajouté à la base.
# =========================

import asyncio
import html
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from html.parser import HTMLParser
from pathlib import Path
import tkinter as tk
from tkinter import messagebox, ttk


APP_TITLE = "Caméra de terrain"
APP_DIR = Path(sys.executable if getattr(sys, "frozen", False) else __file__).resolve().parent
DOWNLOAD_DIR = APP_DIR / "captures_camera"
APP_DATA_DIR = (
    Path(os.environ.get("APPDATA", Path.home() / "AppData" / "Roaming")) / "CameraTerrain"
    if sys.platform == "win32"
    else Path.home() / ".config" / "camera-terrain"
)
CONFIG_FILE = APP_DATA_DIR / "settings.json"
HTTP_TIMEOUT = 10
MAX_RESPONSE_BYTES = 2 * 1024 * 1024
MAX_FILES = 5000
MAX_LOG_CHARS = 32_000

COLORS = {
    "background": "#141415",
    "deep": "#101011",
    "surface": "#1b1b1d",
    "raised": "#242426",
    "line": "#343437",
    "text": "#ededed",
    "secondary": "#b2b2b7",
    "muted": "#8a8a90",
    "amber": "#e0aa53",
    "amber_dark": "#261f14",
    "green": "#63bd8b",
    "red": "#df7777",
}


def _default_config() -> dict[str, str]:
    return {
        "CAMERA_IP": CAMERA_IP,
        "CMD_LIST_FILES": CMD_LIST_FILES,
        "CMD_DOWNLOAD_BASE": CMD_DOWNLOAD_BASE,
        "CMD_TAKE_PHOTO": CMD_TAKE_PHOTO,
        "CMD_GET_STATUS": CMD_GET_STATUS,
        "RTSP_URL": RTSP_URL,
        "BLE_MAC_ADDRESS": BLE_MAC_ADDRESS,
        "BLE_UUID_SERVICE": BLE_UUID_SERVICE,
        "BLE_UUID_CHAR": BLE_UUID_CHAR,
        "BLE_WAKEUP_HEX": BLE_WAKEUP_HEX,
    }


def _load_config() -> tuple[dict[str, str], str | None]:
    """Charge les paramètres utilisateur, en signalant les erreurs de fichier."""
    config = _default_config()
    try:
        payload = json.loads(CONFIG_FILE.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return config, None
    except (OSError, UnicodeError) as exc:
        return config, f"Impossible de lire {CONFIG_FILE} : {exc}"
    except json.JSONDecodeError as exc:
        return config, f"Le fichier {CONFIG_FILE} contient un JSON invalide : {exc}"

    if not isinstance(payload, dict):
        return config, f"Le fichier {CONFIG_FILE} doit contenir un objet JSON."

    invalid_keys: list[str] = []
    for key in config:
        value = payload.get(key, config[key])
        if isinstance(value, str):
            config[key] = value
        else:
            invalid_keys.append(key)
    if invalid_keys:
        return config, "Valeur invalide pour : " + ", ".join(invalid_keys)
    return config, None


def _save_config(config: dict[str, str]) -> None:
    """Enregistre la configuration de façon atomique dans le profil utilisateur."""
    APP_DATA_DIR.mkdir(parents=True, exist_ok=True)
    temporary = CONFIG_FILE.with_name(CONFIG_FILE.name + ".tmp")
    temporary.write_text(
        json.dumps(config, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    temporary.replace(CONFIG_FILE)


def _camera_url(
    endpoint: str,
    camera_ip: str,
    *,
    setting_name: str = "endpoint",
    **values: str,
) -> str:
    """Construit une URL caméra à partir d'un endpoint absolu ou relatif."""
    if not endpoint.strip():
        raise ValueError(
            f"{setting_name} n’est pas configuré. "
            "Renseignez-le dans l’onglet Paramètres."
        )

    replacements = {"CAMERA_IP": camera_ip, **values}
    for key, value in replacements.items():
        endpoint = endpoint.replace("{" + key + "}", urllib.parse.quote(str(value), safe=""))

    parsed = urllib.parse.urlsplit(endpoint)
    if parsed.scheme in ("http", "https") and parsed.netloc:
        return endpoint
    if not camera_ip.strip():
        raise ValueError("CAMERA_IP doit être renseignée dans l’onglet Paramètres pour un endpoint relatif.")
    root = "http://" + camera_ip.strip().rstrip("/") + "/"
    return urllib.parse.urljoin(root, endpoint.lstrip("/") if not endpoint.startswith("/") else endpoint)


def _http_get(url: str) -> tuple[int, str, int]:
    """Lit une petite réponse de contrôle sans laisser grossir la mémoire."""
    request = urllib.request.Request(
        url,
        headers={"User-Agent": "CameraTerrain/1.0", "Accept": "*/*"},
        method="GET",
    )
    with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT) as response:
        content = response.read(MAX_RESPONSE_BYTES + 1)
        if len(content) > MAX_RESPONSE_BYTES:
            raise ValueError("Réponse trop volumineuse (limite de 2 Mio)")
        charset = response.headers.get_content_charset() or "utf-8"
        return response.status, content.decode(charset, errors="replace"), len(content)


class _LinkParser(HTMLParser):
    """Extrait les liens d'un index de fichiers HTML simple."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.links: list[dict[str, str]] = []
        self._href: str | None = None
        self._text: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag.lower() == "a":
            self._href = dict(attrs).get("href")
            self._text = []

    def handle_data(self, data: str) -> None:
        if self._href is not None:
            self._text.append(data)

    def handle_endtag(self, tag: str) -> None:
        if tag.lower() == "a" and self._href is not None:
            title = "".join(self._text).strip()
            href = html.unescape(self._href).strip()
            if href and href not in ("../", "./"):
                self.links.append({"name": title or urllib.parse.unquote(href.rsplit("/", 1)[-1]), "url": href})
            self._href = None
            self._text = []


def _file_records(payload: str) -> list[dict[str, object]]:
    """Normalise les formats courants JSON, HTML et texte brut en lignes de fichiers."""
    records: object
    try:
        records = json.loads(payload)
    except json.JSONDecodeError:
        parser = _LinkParser()
        parser.feed(payload)
        if parser.links:
            records = parser.links
        else:
            records = [
                line.strip()
                for line in payload.splitlines()
                if line.strip() and not line.lstrip().startswith(("#", "//"))
            ]

    if isinstance(records, dict):
        for key in ("files", "items", "records", "photos", "videos", "data", "result"):
            candidate = records.get(key)
            if isinstance(candidate, list):
                records = candidate
                break
        else:
            # Une réponse qui décrit un seul fichier reste utile comme une liste.
            records = [records] if any(key in records for key in ("name", "filename", "file", "path", "url")) else []

    if not isinstance(records, list):
        raise ValueError("Format de réponse non reconnu : attendez une liste JSON, un index HTML ou une liste de noms")

    rows: list[dict[str, object]] = []
    for raw in records[:MAX_FILES]:
        if isinstance(raw, str):
            name, path, url, size, file_id = raw.strip(), raw.strip(), "", None, ""
        elif isinstance(raw, dict):
            path = str(raw.get("path") or raw.get("file") or raw.get("filename") or raw.get("name") or "")
            url = str(raw.get("downloadUrl") or raw.get("download_url") or raw.get("url") or raw.get("href") or "")
            file_id = str(raw.get("id") or raw.get("fileId") or raw.get("file_id") or "")
            name = str(raw.get("name") or raw.get("filename") or raw.get("fileName") or "")
            name = name or urllib.parse.unquote(path.rsplit("/", 1)[-1]) or file_id
            size = raw.get("size") or raw.get("filesize") or raw.get("fileSize")
        else:
            continue

        name = name.strip()
        if not name or name in (".", ".."):
            continue
        suffix = Path(name.replace("\\", "/")).suffix.lower()
        kind = "Vidéo" if suffix in (".mp4", ".mov", ".avi", ".mkv", ".m4v") else "Photo"
        try:
            size_value = int(size) if size is not None else None
        except (TypeError, ValueError):
            size_value = None
        rows.append({
            "name": name,
            "path": path or name,
            "url": url,
            "id": file_id,
            "size": size_value,
            "kind": kind,
        })
    return rows


def _safe_filename(name: str) -> str:
    """Retire les séparateurs et caractères interdits avant d'écrire sur disque."""
    leaf = re.split(r"[/\\]", name)[-1]
    safe = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", leaf).strip(" .")
    return safe or "capture"


def _format_size(size: object) -> str:
    if not isinstance(size, int) or size < 0:
        return "—"
    if size < 1024:
        return f"{size} o"
    if size < 1024 * 1024:
        return f"{size / 1024:.1f} Ko"
    return f"{size / (1024 * 1024):.1f} Mo"


class CameraApp:
    def __init__(self, root: tk.Tk) -> None:
        self.root = root
        self.root.title(APP_TITLE)
        self.root.geometry("1080x800")
        self.root.minsize(900, 680)
        self.root.configure(bg=COLORS["background"])
        self.events: queue.Queue[tuple[str, object]] = queue.Queue()
        self.busy = False
        self.files: dict[str, dict[str, object]] = {}
        self._log_text = ""
        self.config, self.config_load_error = _load_config()
        self.setting_vars: dict[str, tk.StringVar] = {}

        self._configure_style()
        self._build_ui()
        self._draw_camera_scene()
        self._append_log("Prêt. Renseignez la caméra dans l’onglet Paramètres.")
        if self.config_load_error:
            self._append_log("Erreur de configuration : " + self.config_load_error)
            messagebox.showwarning(
                "Configuration non chargée",
                self.config_load_error
                + "\n\nLes paramètres concernés utilisent leurs valeurs par défaut.",
                parent=self.root,
            )
        self.root.after(100, self._drain_events)
        self.root.protocol("WM_DELETE_WINDOW", self._close)

    def _configure_style(self) -> None:
        style = ttk.Style(self.root)
        try:
            style.theme_use("clam")
        except tk.TclError:
            pass

        style.configure(
            ".",
            background=COLORS["background"],
            foreground=COLORS["text"],
            font=("Segoe UI", 10),
        )
        style.configure("TFrame", background=COLORS["background"])
        style.configure("Panel.TFrame", background=COLORS["surface"])
        style.configure("TNotebook", background=COLORS["background"], borderwidth=0)
        style.configure(
            "TNotebook.Tab",
            background=COLORS["surface"],
            foreground=COLORS["secondary"],
            padding=(16, 8),
        )
        style.map(
            "TNotebook.Tab",
            background=[("selected", COLORS["raised"]), ("active", COLORS["line"])],
            foreground=[("selected", COLORS["text"])],
        )
        style.configure("TLabel", background=COLORS["background"], foreground=COLORS["text"])
        style.configure("Muted.TLabel", foreground=COLORS["secondary"])
        style.configure("Small.TLabel", foreground=COLORS["muted"], font=("Segoe UI", 9))
        style.configure("Title.TLabel", font=("Segoe UI", 21, "normal"), foreground=COLORS["text"])
        style.configure("Section.TLabel", font=("Segoe UI", 11, "bold"), foreground=COLORS["text"])
        style.configure(
            "TButton",
            background=COLORS["raised"],
            foreground=COLORS["text"],
            bordercolor=COLORS["line"],
            lightcolor=COLORS["raised"],
            darkcolor=COLORS["raised"],
            padding=(12, 9),
            relief="flat",
        )
        style.map(
            "TButton",
            background=[("disabled", COLORS["surface"]), ("pressed", COLORS["line"]), ("active", "#303033")],
            foreground=[("disabled", COLORS["muted"])],
            relief=[("pressed", "flat"), ("!pressed", "flat")],
        )
        style.configure(
            "Accent.TButton",
            background=COLORS["amber"],
            foreground="#17130d",
            bordercolor=COLORS["amber"],
            lightcolor=COLORS["amber"],
            darkcolor=COLORS["amber"],
            font=("Segoe UI", 10, "bold"),
        )
        style.map(
            "Accent.TButton",
            background=[("disabled", COLORS["raised"]), ("pressed", "#c48d38"), ("active", "#e9b86c")],
            foreground=[("disabled", COLORS["muted"])],
        )
        style.configure(
            "Treeview",
            background=COLORS["surface"],
            fieldbackground=COLORS["surface"],
            foreground=COLORS["text"],
            bordercolor=COLORS["line"],
            rowheight=30,
            font=("Segoe UI", 10),
        )
        style.configure(
            "Treeview.Heading",
            background=COLORS["raised"],
            foreground=COLORS["secondary"],
            bordercolor=COLORS["line"],
            font=("Segoe UI", 9, "bold"),
            padding=(8, 8),
        )
        style.map(
            "Treeview",
            background=[("selected", COLORS["amber_dark"])],
            foreground=[("selected", COLORS["text"])],
        )
        style.configure(
            "Horizontal.TProgressbar",
            background=COLORS["amber"],
            troughcolor=COLORS["raised"],
            bordercolor=COLORS["raised"],
            lightcolor=COLORS["amber"],
            darkcolor=COLORS["amber"],
        )

    def _build_ui(self) -> None:
        self.notebook = ttk.Notebook(self.root)
        self.notebook.pack(fill="both", expand=True)
        self.control_tab = ttk.Frame(self.notebook)
        self.settings_tab = ttk.Frame(self.notebook)
        self.notebook.add(self.control_tab, text="Pilotage")
        self.notebook.add(self.settings_tab, text="Paramètres")

        shell = ttk.Frame(self.control_tab, padding=(24, 20, 24, 16))
        shell.pack(fill="both", expand=True)
        shell.columnconfigure(0, weight=1)
        shell.rowconfigure(4, weight=1)
        shell.rowconfigure(5, weight=1)

        header = ttk.Frame(shell)
        header.grid(row=0, column=0, sticky="ew", pady=(0, 16))
        header.columnconfigure(0, weight=1)
        ttk.Label(header, text="Caméra de terrain", style="Title.TLabel").grid(row=0, column=0, sticky="w")
        ttk.Label(
            header,
            text="Connexion locale · Photos et vidéos",
            style="Muted.TLabel",
        ).grid(row=1, column=0, sticky="w", pady=(2, 0))

        self.connection_label = tk.Label(
            header,
            text="  Hors ligne",
            bg=COLORS["raised"],
            fg=COLORS["secondary"],
            padx=10,
            pady=6,
            font=("Segoe UI", 9),
        )
        self.connection_label.grid(row=0, column=1, rowspan=2, sticky="e")
        self.connection_dot = tk.Canvas(
            self.connection_label, width=8, height=8, bg=COLORS["raised"], highlightthickness=0
        )
        self.connection_dot.create_oval(1, 1, 7, 7, fill=COLORS["muted"], outline="")
        self.connection_dot.place(x=0, y=8)

        self.scene = tk.Canvas(
            shell,
            height=144,
            bg=COLORS["deep"],
            highlightthickness=1,
            highlightbackground=COLORS["line"],
        )
        self.scene.grid(row=1, column=0, sticky="ew", pady=(0, 16))
        self.scene.bind("<Configure>", lambda _event: self._draw_camera_scene())

        actions = ttk.Frame(shell)
        actions.grid(row=2, column=0, sticky="ew", pady=(0, 16))
        for column in range(4):
            actions.columnconfigure(column, weight=1, uniform="action")

        self._add_action(actions, "1. Réveiller le Wi-Fi", "Bluetooth ou connexion manuelle", 0, self.wake_wifi)
        self._add_action(actions, "2. Tester / état", "Lire la réponse de la caméra", 1, self.check_status)
        self._add_action(actions, "3. Voir le direct", "Ouvrir avec VLC ou FFplay", 2, self.open_stream)
        self._add_action(actions, "Prendre une photo", "Déclencher à distance", 3, self.take_photo)
        self._add_action(actions, "4. Lister les fichiers", "Photos et vidéos de la carte SD", 4, self.list_files)
        self.download_selected_button = self._add_action(
            actions, "5. Télécharger la sélection", "Enregistrer dans captures_camera", 5, self.download_selected, accent=True
        )
        self._add_action(actions, "Tout télécharger", "Récupérer la liste complète", 6, self.download_all)

        file_header = ttk.Frame(shell)
        file_header.grid(row=3, column=0, sticky="ew", pady=(0, 8))
        file_header.columnconfigure(0, weight=1)
        ttk.Label(file_header, text="Fichiers de la caméra", style="Section.TLabel").grid(row=0, column=0, sticky="w")
        self.file_count = ttk.Label(file_header, text="Aucun fichier listé", style="Small.TLabel")
        self.file_count.grid(row=0, column=1, sticky="e")

        table_frame = ttk.Frame(shell, style="Panel.TFrame")
        table_frame.grid(row=4, column=0, sticky="nsew", pady=(0, 14))
        table_frame.columnconfigure(0, weight=1)
        table_frame.rowconfigure(0, weight=1)
        self.table = ttk.Treeview(
            table_frame,
            columns=("kind", "size"),
            show="tree headings",
            selectmode="extended",
        )
        self.table.heading("#0", text="Nom", anchor="w")
        self.table.heading("kind", text="Type", anchor="w")
        self.table.heading("size", text="Taille", anchor="e")
        self.table.column("#0", width=560, minwidth=280, anchor="w")
        self.table.column("kind", width=120, minwidth=90, anchor="w", stretch=False)
        self.table.column("size", width=120, minwidth=80, anchor="e", stretch=False)
        self.table.grid(row=0, column=0, sticky="nsew")
        scrollbar = ttk.Scrollbar(table_frame, orient="vertical", command=self.table.yview)
        scrollbar.grid(row=0, column=1, sticky="ns")
        self.table.configure(yscrollcommand=scrollbar.set)
        self.table.bind("<Double-1>", lambda _event: self.download_selected())

        footer = ttk.Frame(shell)
        footer.grid(row=5, column=0, sticky="nsew")
        footer.columnconfigure(0, weight=1)
        footer.rowconfigure(1, weight=1)
        progress_row = ttk.Frame(footer)
        progress_row.grid(row=0, column=0, sticky="ew", pady=(0, 8))
        progress_row.columnconfigure(0, weight=1)
        self.progress = ttk.Progressbar(progress_row, mode="determinate", maximum=100, value=0)
        self.progress.grid(row=0, column=0, sticky="ew", padx=(0, 12))
        self.progress_label = ttk.Label(progress_row, text="Prêt", style="Small.TLabel", width=24, anchor="e")
        self.progress_label.grid(row=0, column=1, sticky="e")

        log_header = ttk.Frame(footer)
        log_header.grid(row=1, column=0, sticky="ew", pady=(0, 6))
        log_header.columnconfigure(0, weight=1)
        ttk.Label(log_header, text="Journal de liaison", style="Section.TLabel").grid(row=0, column=0, sticky="w")
        self.log_box = tk.Text(
            footer,
            height=6,
            wrap="word",
            state="disabled",
            bg=COLORS["deep"],
            fg=COLORS["secondary"],
            insertbackground=COLORS["text"],
            selectbackground=COLORS["amber_dark"],
            relief="flat",
            padx=10,
            pady=8,
            font=("Consolas", 9),
            highlightthickness=1,
            highlightbackground=COLORS["line"],
        )
        self.log_box.grid(row=2, column=0, sticky="nsew")
        footer.rowconfigure(2, weight=1)
        self._build_settings_ui(self.settings_tab)

    def _build_settings_ui(self, parent: ttk.Frame) -> None:
        shell = ttk.Frame(parent, padding=(24, 20, 24, 16))
        shell.pack(fill="both", expand=True)
        shell.columnconfigure(0, weight=1)
        header = ttk.Frame(shell)
        header.grid(row=0, column=0, sticky="ew", pady=(0, 20))
        ttk.Label(header, text="Paramètres caméra", style="Title.TLabel").grid(
            row=0, column=0, sticky="w"
        )
        ttk.Label(
            header,
            text="Modifiez les adresses et commandes puis enregistrez-les pour les prochains lancements.",
            style="Muted.TLabel",
            wraplength=900,
        ).grid(row=1, column=0, sticky="w", pady=(4, 0))

        cards = ttk.Frame(shell)
        cards.grid(row=1, column=0, sticky="new")
        cards.columnconfigure(0, weight=3, uniform="settings")
        cards.columnconfigure(1, weight=2, uniform="settings")

        network = ttk.Frame(cards, style="Panel.TFrame", padding=16)
        network.grid(row=0, column=0, sticky="new", padx=(0, 8))
        network.columnconfigure(0, weight=1)
        ttk.Label(network, text="Réseau et commandes HTTP", style="Section.TLabel").grid(
            row=0, column=0, sticky="w", pady=(0, 12)
        )
        network_fields = (
            ("CAMERA_IP", "Adresse IP ou nom d’hôte"),
            ("CMD_GET_STATUS", "Endpoint état caméra"),
            ("CMD_LIST_FILES", "Endpoint liste des fichiers"),
            ("CMD_DOWNLOAD_BASE", "Base de téléchargement"),
            ("CMD_TAKE_PHOTO", "Endpoint prise de photo"),
            ("RTSP_URL", "URL du flux vidéo RTSP"),
        )
        for row, (key, label) in enumerate(network_fields, start=1):
            self._add_setting_field(network, row, key, label)

        bluetooth = ttk.Frame(cards, style="Panel.TFrame", padding=16)
        bluetooth.grid(row=0, column=1, sticky="new", padx=(8, 0))
        bluetooth.columnconfigure(0, weight=1)
        ttk.Label(bluetooth, text="Réveil Bluetooth", style="Section.TLabel").grid(
            row=0, column=0, sticky="w", pady=(0, 12)
        )
        bluetooth_fields = (
            ("BLE_MAC_ADDRESS", "Adresse MAC BLE"),
            ("BLE_UUID_SERVICE", "UUID du service"),
            ("BLE_UUID_CHAR", "UUID de la caractéristique"),
            ("BLE_WAKEUP_HEX", "Trame hexadécimale"),
        )
        for row, (key, label) in enumerate(bluetooth_fields, start=1):
            self._add_setting_field(bluetooth, row, key, label)

        ttk.Label(
            shell,
            text=f"Fichier de configuration : {CONFIG_FILE}",
            style="Small.TLabel",
            wraplength=900,
        ).grid(row=2, column=0, sticky="w", pady=(16, 8))
        ttk.Button(
            shell,
            text="Enregistrer les paramètres",
            style="Accent.TButton",
            command=self.save_settings,
        ).grid(row=3, column=0, sticky="e")

    def _add_setting_field(
        self,
        parent: ttk.Frame,
        row: int,
        key: str,
        label: str,
    ) -> None:
        ttk.Label(parent, text=f"{key} — {label}", style="Small.TLabel").grid(
            row=row * 2 - 1, column=0, sticky="w", pady=(8, 4)
        )
        variable = tk.StringVar(value=self.config[key])
        self.setting_vars[key] = variable
        ttk.Entry(parent, textvariable=variable).grid(
            row=row * 2, column=0, sticky="ew"
        )

    def save_settings(self) -> None:
        updated = {key: variable.get().strip() for key, variable in self.setting_vars.items()}
        try:
            _save_config(updated)
        except OSError as exc:
            self._append_log(f"Impossible d’enregistrer la configuration : {exc}")
            messagebox.showerror(
                "Enregistrement impossible",
                f"Impossible d’écrire le fichier de configuration :\n{CONFIG_FILE}\n\n{exc}",
                parent=self.root,
            )
            return

        self.config = updated
        self._append_log(f"Paramètres enregistrés : {CONFIG_FILE}")
        messagebox.showinfo(
            "Paramètres enregistrés",
            "Les réglages sont enregistrés et actifs immédiatement.",
            parent=self.root,
        )

    def _add_action(
        self,
        parent: ttk.Frame,
        title: str,
        subtitle: str,
        index: int,
        command: object,
        accent: bool = False,
    ) -> ttk.Button:
        row, column = divmod(index, 4)
        cell = ttk.Frame(parent)
        cell.grid(row=row, column=column, sticky="nsew", padx=(0 if column == 0 else 6, 6), pady=(0, 8))
        cell.columnconfigure(0, weight=1)
        button = ttk.Button(
            cell,
            text=title,
            command=command,  # type: ignore[arg-type]
            style="Accent.TButton" if accent else "TButton",
        )
        button.grid(row=0, column=0, sticky="ew")
        ttk.Label(cell, text=subtitle, style="Small.TLabel").grid(row=1, column=0, sticky="w", padx=(4, 0), pady=(4, 0))
        return button

    def _draw_camera_scene(self) -> None:
        if not hasattr(self, "scene"):
            return
        canvas = self.scene
        canvas.delete("all")
        width = max(canvas.winfo_width(), 500)
        height = 144
        canvas.configure(bg=COLORS["deep"])
        canvas.create_rectangle(0, 0, width, height, fill=COLORS["deep"], outline="")

        # Un relief de forêt et une caméra au repos évoquent le terrain sans image lourde.
        horizon = 111
        canvas.create_line(0, horizon, width, horizon, fill="#34332f", width=1)
        canvas.create_polygon(
            0, horizon, 62, 70, 116, horizon, 176, 82, 236, horizon,
            300, 62, 360, horizon, 428, 78, 492, horizon,
            560, 67, 626, horizon, 694, 84, 750, horizon,
            width, 76, width, height, 0, height,
            fill="#191a19", outline="",
        )
        canvas.create_oval(width - 95, 22, width - 77, 40, fill=COLORS["amber"], outline="")
        canvas.create_text(
            28, 29, anchor="w", text="Veille de la caméra",
            fill=COLORS["text"], font=("Segoe UI", 15),
        )
        canvas.create_text(
            28, 54, anchor="w", text="Connectez-vous au Wi-Fi de l’appareil pour accéder aux captures",
            fill=COLORS["secondary"], font=("Segoe UI", 9),
        )
        canvas.create_text(
            width - 28, 128, anchor="e", text="LIAISON LOCALE",
            fill=COLORS["muted"], font=("Consolas", 8),
        )

        # Silhouette géométrique discrète de la caméra et de son panneau solaire.
        cam_x = width - 190
        canvas.create_rectangle(cam_x, 72, cam_x + 76, 100, fill="#272725", outline="#555044")
        canvas.create_rectangle(cam_x + 11, 61, cam_x + 65, 69, fill="#34322c", outline="#555044")
        canvas.create_oval(cam_x + 52, 79, cam_x + 69, 96, fill="#151516", outline=COLORS["amber"])
        canvas.create_oval(cam_x + 57, 84, cam_x + 64, 91, fill=COLORS["amber"], outline="")
        canvas.create_line(cam_x + 38, 100, cam_x + 38, 111, fill="#555044", width=2)

    def _set_connection(self, online: bool) -> None:
        label = "  Connectée" if online else "  Hors ligne"
        color = COLORS["green"] if online else COLORS["muted"]
        self.connection_label.configure(text=label)
        self.connection_dot.itemconfigure(1, fill=color)

    def _append_log(self, message: str) -> None:
        stamp = time.strftime("%H:%M:%S")
        line = f"[{stamp}] {message}"
        self._log_text = (self._log_text + line + "\n")[-MAX_LOG_CHARS:]
        self.log_box.configure(state="normal")
        self.log_box.delete("1.0", "end")
        self.log_box.insert("end", self._log_text)
        self.log_box.see("end")
        self.log_box.configure(state="disabled")

    def _start_job(self, label: str, operation: object) -> None:
        if self.busy:
            self._append_log("Une opération est déjà en cours.")
            return
        self.busy = True
        self.progress_label.configure(text=label)
        self.progress.configure(value=0)
        self._append_log(label)

        def report_progress(value: float, description: str) -> None:
            self.events.put(("progress", (value, description)))

        def run() -> None:
            try:
                result = operation(report_progress)  # type: ignore[operator]
                self.events.put(("done", result))
            except Exception as exc:
                self.events.put(("error", f"{type(exc).__name__}: {exc}"))

        threading.Thread(target=run, daemon=True, name="camera-io").start()

    def _drain_events(self) -> None:
        try:
            while True:
                kind, payload = self.events.get_nowait()
                if kind == "progress":
                    value, description = payload  # type: ignore[misc]
                    self.progress.configure(value=max(0, min(100, value)))
                    self.progress_label.configure(text=description)
                elif kind == "log":
                    self._append_log(str(payload))
                elif kind == "done":
                    self.busy = False
                    self._handle_result(payload)
                elif kind == "error":
                    self.busy = False
                    self.progress_label.configure(text="Échec")
                    self._set_connection(False)
                    self._append_log("Erreur : " + str(payload))
                    messagebox.showerror("Opération impossible", str(payload), parent=self.root)
        except queue.Empty:
            pass
        self.root.after(100, self._drain_events)

    def _handle_result(self, result: object) -> None:
        if isinstance(result, tuple) and result and result[0] == "files":
            rows = result[1]
            self.files.clear()
            for old_id in self.table.get_children():
                self.table.delete(old_id)
            for index, row in enumerate(rows):
                iid = f"file-{index}"
                self.files[iid] = row
                self.table.insert(
                    "", "end", iid=iid,
                    text=str(row["name"]),
                    values=(row["kind"], _format_size(row["size"])),
                )
            count = len(rows)
            self.file_count.configure(text=f"{count} fichier" if count == 1 else f"{count} fichiers")
            self._set_connection(True)
        elif isinstance(result, tuple) and result and result[0] == "status":
            self._set_connection(True)
            self._append_log("État reçu. La réponse brute est affichée ci-dessus.")
        elif isinstance(result, tuple) and result and result[0] == "download":
            completed, total = result[1], result[2]
            self.progress.configure(value=100)
            self.progress_label.configure(text=f"{completed}/{total} fichiers enregistrés")
            self._set_connection(True)
        else:
            self._set_connection(True)
            self.progress_label.configure(text="Terminé")

    def _request_and_log(self, url: str) -> tuple[int, str]:
        self.events.put(("log", f"GET {url}"))
        status, body, size = _http_get(url)
        excerpt = body[:12_000]
        suffix = "\n… (réponse tronquée dans le journal)" if len(body) > len(excerpt) else ""
        self.events.put(("log", f"Réponse HTTP {status}, {size} octets :\n{excerpt}{suffix}"))
        return status, body

    def wake_wifi(self) -> None:
        ble_address = self.config["BLE_MAC_ADDRESS"]
        service_uuid = self.config["BLE_UUID_SERVICE"]
        characteristic_uuid = self.config["BLE_UUID_CHAR"]
        wakeup_hex = self.config["BLE_WAKEUP_HEX"]
        config = (ble_address, service_uuid, characteristic_uuid, wakeup_hex)
        if not any(value.strip() for value in config):
            messagebox.showinfo(
                "Connexion Wi-Fi",
                "Aucune trame Bluetooth n’est configurée.\n\nConnectez-vous au réseau Wi-Fi de la caméra, puis testez son état.",
                parent=self.root,
            )
            self._append_log("BLE non configuré ; connectez-vous manuellement au Wi-Fi de la caméra.")
            return
        if not all(value.strip() for value in config):
            messagebox.showerror(
                "Configuration BLE incomplète",
                "Renseignez l’adresse MAC, les UUID du service et de la caractéristique, ainsi que la trame hexadécimale.",
                parent=self.root,
            )
            return

        def operation(_progress: object) -> str:
            try:
                payload = bytes.fromhex(wakeup_hex)
            except ValueError as exc:
                raise ValueError("BLE_WAKEUP_HEX doit contenir une suite hexadécimale valide") from exc
            if not payload:
                raise ValueError("BLE_WAKEUP_HEX est vide")
            self.events.put(("log", f"BLE {ble_address} : envoi de {len(payload)} octet(s)"))

            async def send() -> None:
                try:
                    from bleak import BleakClient
                except ImportError as exc:
                    raise RuntimeError("BLE facultatif absent. Installez-le avec : py -m pip install bleak") from exc
                async with BleakClient(ble_address, timeout=12) as client:
                    services = client.services
                    target_service = next(
                        (s for s in services if s.uuid.lower() == service_uuid.lower()), None
                    )
                    if target_service is None:
                        raise RuntimeError(f"Service BLE absent : {service_uuid}")
                    characteristic = next(
                        (
                            c for c in target_service.characteristics
                            if c.uuid.lower() == characteristic_uuid.lower()
                        ),
                        None,
                    )
                    if characteristic is None:
                        raise RuntimeError(f"Caractéristique BLE absente : {characteristic_uuid}")
                    can_respond = "write" in characteristic.properties
                    await client.write_gatt_char(
                        characteristic_uuid, payload, response=can_respond
                    )

            asyncio.run(send())
            return "BLE envoyé"

        self._start_job("Réveil Bluetooth en cours", operation)

    def check_status(self) -> None:
        def operation(_progress: object) -> tuple[str, str]:
            _status, body = self._request_and_log(
                _camera_url(
                    self.config["CMD_GET_STATUS"],
                    self.config["CAMERA_IP"],
                    setting_name="CMD_GET_STATUS",
                )
            )
            return "status", body

        self._start_job("Lecture de l’état caméra", operation)

    def take_photo(self) -> None:
        def operation(_progress: object) -> str:
            _status, body = self._request_and_log(
                _camera_url(
                    self.config["CMD_TAKE_PHOTO"],
                    self.config["CAMERA_IP"],
                    setting_name="CMD_TAKE_PHOTO",
                )
            )
            return body[:200]

        self._start_job("Déclenchement de la photo", operation)

    def list_files(self) -> None:
        def operation(_progress: object) -> tuple[str, list[dict[str, object]]]:
            _status, body = self._request_and_log(
                _camera_url(
                    self.config["CMD_LIST_FILES"],
                    self.config["CAMERA_IP"],
                    setting_name="CMD_LIST_FILES",
                )
            )
            rows = _file_records(body)
            if len(rows) >= MAX_FILES:
                self.events.put(("log", f"Liste limitée aux {MAX_FILES} premières entrées."))
            return "files", rows

        self._start_job("Lecture de la carte SD", operation)

    def open_stream(self) -> None:
        url = self.config["RTSP_URL"].strip()
        if not url.startswith("rtsp://"):
            messagebox.showerror(
                "Flux non configuré",
                "Renseignez une URL commençant par rtsp:// dans l’onglet Paramètres.",
                parent=self.root,
            )
            return
        player = shutil.which("vlc") or shutil.which("ffplay")
        if not player:
            messagebox.showerror(
                "Lecteur introuvable",
                "Installez VLC ou FFplay et vérifiez que son exécutable est accessible via PATH.",
                parent=self.root,
            )
            return
        if Path(player).name.lower().startswith("vlc"):
            command = [player, "--no-video-title-show", url]
        else:
            command = [
                player, "-loglevel", "warning", "-fflags", "nobuffer",
                "-flags", "low_delay", "-framedrop", "-rtsp_transport", "tcp",
                "-window_title", APP_TITLE, url,
            ]
        try:
            options: dict[str, object] = {
                "stdin": subprocess.DEVNULL,
                "stdout": subprocess.DEVNULL,
                "stderr": subprocess.DEVNULL,
                "close_fds": True,
            }
            if sys.platform == "win32":
                options["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
            subprocess.Popen(command, **options)
            self._append_log(f"Ouverture du flux dans {Path(player).name} : {url}")
            self.progress_label.configure(text="Flux ouvert dans le lecteur")
        except OSError as exc:
            self._append_log(f"Impossible de lancer le lecteur : {exc}")
            messagebox.showerror("Lancement impossible", str(exc), parent=self.root)

    def _download_url(self, row: dict[str, object]) -> str:
        base = self.config["CMD_DOWNLOAD_BASE"].strip()
        if not base:
            raise ValueError(
                "CMD_DOWNLOAD_BASE n’est pas configuré. "
                "Renseignez-le dans l’onglet Paramètres."
            )

        raw_url = str(row.get("url") or "")
        if raw_url:
            resolved = urllib.parse.urljoin(
                _camera_url(
                    self.config["CMD_LIST_FILES"],
                    self.config["CAMERA_IP"],
                    setting_name="CMD_LIST_FILES",
                ),
                raw_url,
            )
            expected = urllib.parse.urlsplit(
                _camera_url(
                    base,
                    self.config["CAMERA_IP"],
                    setting_name="CMD_DOWNLOAD_BASE",
                )
            )
            candidate = urllib.parse.urlsplit(resolved)
            if candidate.scheme not in ("http", "https") or candidate.netloc.lower() != expected.netloc.lower():
                raise ValueError("Le lien du fichier pointe vers un autre hôte que la caméra ; téléchargement refusé")
            return resolved

        values = {
            "name": str(row["name"]),
            "path": str(row["path"]),
            "id": str(row.get("id") or row["name"]),
            "url": "",
        }
        template_keys = ("{name}", "{path}", "{id}", "{url}")
        if any(key in base for key in template_keys):
            return _camera_url(
                base,
                self.config["CAMERA_IP"],
                setting_name="CMD_DOWNLOAD_BASE",
                **values,
            )
        encoded_name = urllib.parse.quote(str(row["path"]), safe="")
        separator = "" if base.endswith(("/", "=", "?")) else "/"
        return _camera_url(
            base.rstrip("/") + separator + encoded_name,
            self.config["CAMERA_IP"],
            setting_name="CMD_DOWNLOAD_BASE",
        )

    def _download_one(
        self,
        row: dict[str, object],
        progress: object,
        index: int,
        total: int,
    ) -> None:
        url = self._download_url(row)
        self.events.put(("log", f"Téléchargement GET {url}"))
        DOWNLOAD_DIR.mkdir(parents=True, exist_ok=True)
        filename = _safe_filename(str(row["name"]))
        destination = DOWNLOAD_DIR / filename
        stem, suffix = destination.stem, destination.suffix
        attempt = 2
        while destination.exists():
            destination = DOWNLOAD_DIR / f"{stem} ({attempt}){suffix}"
            attempt += 1

        request = urllib.request.Request(url, headers={"User-Agent": "CameraTerrain/1.0"}, method="GET")
        temporary = destination.with_name(destination.name + ".part")
        try:
            with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT) as response:
                length_text = response.headers.get("Content-Length")
                length = int(length_text) if length_text and length_text.isdigit() else 0
                received = 0
                with temporary.open("wb") as target:
                    while True:
                        chunk = response.read(64 * 1024)
                        if not chunk:
                            break
                        target.write(chunk)
                        received += len(chunk)
                        if length:
                            fraction = min(received / length, 1.0)
                            percentage = ((index + fraction) / total) * 100
                            progress(percentage, f"{destination.name} · {_format_size(received)}")  # type: ignore[operator]
                        else:
                            percentage = (index / total) * 100
                            progress(percentage, f"{destination.name} · {_format_size(received)}")  # type: ignore[operator]
            temporary.replace(destination)
        except Exception:
            try:
                temporary.unlink(missing_ok=True)
            except OSError:
                pass
            raise
        self.events.put(("log", f"Enregistré : {destination} ({_format_size(received)})"))

    def _download_rows(self, rows: list[dict[str, object]], progress: object) -> tuple[str, int, int]:
        if not rows:
            raise ValueError("Aucun fichier à télécharger. Listez d’abord les fichiers de la caméra.")
        completed = 0
        for index, row in enumerate(rows):
            self._download_one(row, progress, index, len(rows))
            completed += 1
        return "download", completed, len(rows)

    def download_selected(self) -> None:
        selected = self.table.selection()
        rows = [self.files[item] for item in selected if item in self.files]
        if not rows:
            messagebox.showinfo("Sélection requise", "Sélectionnez un ou plusieurs fichiers dans la liste.", parent=self.root)
            return
        self._start_job(
            f"Téléchargement de {len(rows)} fichier(s)",
            lambda progress: self._download_rows(rows, progress),
        )

    def download_all(self) -> None:
        rows = list(self.files.values())
        self._start_job(
            f"Téléchargement de {len(rows)} fichier(s)",
            lambda progress: self._download_rows(rows, progress),
        )

    def _close(self) -> None:
        if self.busy:
            if not messagebox.askyesno(
                "Opération en cours",
                "Une opération réseau est en cours. Fermer la fenêtre quand même ?",
                parent=self.root,
            ):
                return
        self.root.destroy()


def main() -> None:
    root = tk.Tk()
    CameraApp(root)
    root.mainloop()


if __name__ == "__main__":
    main()
