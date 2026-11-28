#!/usr/bin/env python3
"""Vérifie les liens relatifs et les ancres de la documentation du dépôt (CI, job « docs »).

Usage : python3 scripts/check-doc-links.py [fichiers .md…]   (par défaut : les .md du dépôt)

Contrôle, dans les liens Markdown `[texte](cible)` et les `href="…"` / `src="…"` HTML :
- qu'un fichier ou dossier relatif existe ;
- qu'une ancre `#…` correspond à un titre du fichier visé, calculée comme GitHub
  (minuscules, ponctuation retirée, espaces remplacés par des tirets, suffixe -1, -2… en cas
  de doublon).
Les liens externes (http, https, mailto) ne sont pas suivis : pas de faux échecs réseau.
"""
import re
import sys
import unicodedata
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SKIP_DIRS = {"target", ".git", "node_modules"}
LINK_MD = re.compile(r"(?<!!)\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)|!\[[^\]]*\]\(([^)\s]+)\)")
LINK_HTML = re.compile(r"""(?:href|src|srcset)=["']([^"']+)["']""")
HEADING = re.compile(r"^(#{1,6})\s+(.*?)\s*#*\s*$")


def slug(title: str) -> str:
    """Ancre d'un titre, comme GitHub."""
    text = re.sub(r"`([^`]*)`", r"\1", title)
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    text = re.sub(r"<[^>]+>", "", text).strip().lower()
    out = []
    for ch in text:
        cat = unicodedata.category(ch)
        if ch in " -":
            out.append("-" if ch == " " else ch)
        elif ch == "_" or cat[0] in ("L", "N") or cat == "Mn":
            out.append(ch)
    return "".join(out)


def anchors(path: Path) -> set:
    seen = {}
    result = set()
    in_code = False
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.lstrip().startswith("```"):
            in_code = not in_code
            continue
        if in_code:
            continue
        m = HEADING.match(line)
        if not m:
            continue
        base = slug(m.group(2))
        n = seen.get(base, 0)
        seen[base] = n + 1
        result.add(base if n == 0 else f"{base}-{n}")
    return result


def targets(text: str):
    in_code = False
    for lineno, line in enumerate(text.splitlines(), 1):
        if line.lstrip().startswith("```"):
            in_code = not in_code
            continue
        if in_code:
            continue
        line = re.sub(r"`[^`]*`", "", line)
        for m in LINK_MD.finditer(line):
            yield lineno, m.group(1) or m.group(2)
        for m in LINK_HTML.finditer(line):
            yield lineno, m.group(1).split()[0]


def check(md: Path) -> list:
    errors = []
    cache = {}
    for lineno, target in targets(md.read_text(encoding="utf-8")):
        if re.match(r"^[a-z][a-z0-9+.-]*:", target, re.I) or target.startswith("//"):
            continue
        path_part, _, frag = target.partition("#")
        dest = md if not path_part else (md.parent / path_part).resolve()
        where = f"{md.relative_to(ROOT)}:{lineno}"
        if not dest.exists():
            errors.append(f"{where}: cible introuvable : {target}")
            continue
        if frag and dest.is_file() and dest.suffix == ".md":
            if dest not in cache:
                cache[dest] = anchors(dest)
            if frag.lower() not in cache[dest]:
                errors.append(f"{where}: ancre introuvable : {target}")
    return errors


def main() -> int:
    files = [Path(a).resolve() for a in sys.argv[1:]] or sorted(
        p for p in ROOT.rglob("*.md") if not SKIP_DIRS & set(p.relative_to(ROOT).parts)
    )
    errors = [e for f in files for e in check(f)]
    for e in errors:
        print(f"::error::{e}")
    print(f"{len(files)} fichier(s) .md vérifié(s), {len(errors)} lien(s) cassé(s).")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
