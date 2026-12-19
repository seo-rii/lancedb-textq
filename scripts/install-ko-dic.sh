#!/bin/sh
set -eu
if [ "$#" -gt 1 ]; then
    echo "Usage: $0 [MODEL_HOME]" >&2
    exit 2
fi

# Use only the Python standard library. The target path must match the path
# used at runtime, including when copying the model between Docker stages.
exec python3 - "${1:-${LANCE_LANGUAGE_MODEL_HOME:-.models}}" <<'PY'
import hashlib
import io
import json
from pathlib import Path
import shutil
import sys
import tempfile
import time
from urllib.request import urlopen
import zipfile

version = "3.0.7"  # Must match lindera in Cargo.lock.
release = f"https://github.com/lindera/lindera/releases/download/v{version}"
raw = "https://raw.githubusercontent.com/lindera"
home = Path(sys.argv[1]).resolve()
dest = home / "lindera" / "ko-dic"
files = {
    "char_def.bin", "dict.da", "dict.vals", "dict.words", "dict.wordsidx",
    "matrix.mtx", "metadata.json", "unk.bin",
}


def fetch(url, digest):
    for attempt in range(3):
        try:
            with urlopen(url, timeout=60) as r:
                body = r.read()
            break
        except OSError:
            if attempt == 2:
                raise
            time.sleep(2 ** attempt)
    if hashlib.sha256(body).hexdigest() != digest:
        sys.exit(f"Checksum mismatch for {url}")
    return body


# Remove case particles, auxiliary particles and endings for keyword search.
config = f"""segmenter:
  mode: normal
  dictionary: {json.dumps(str(dest / 'main'), ensure_ascii=False)}
token_filters:
  - kind: korean_stop_tags
    args:
      tags: [JKS, JKC, JKG, JKO, JKB, JKV, JKQ, JX, JC, EP, EF, EC, ETN, ETM]
"""

if dest.exists():
    if not ((dest / "VERSION").is_file() and (dest / "VERSION").read_text().strip() == version
            and (dest / "config.yml").is_file() and (dest / "config.yml").read_text() == config
            and all((dest / "main" / f).is_file() for f in files)):
        sys.exit(f"Refusing to overwrite {dest}. Use a new model directory.")
else:
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest.parent) as tmp:
        stage = Path(tmp) / "ko-dic"
        (stage / "main").mkdir(parents=True)
        archive = fetch(
            f"{release}/lindera-ko-dic-{version}.zip",
            "c11bbde53692662b3941a6b8c24c7b81bac90a518c5994e8418b10843249fbf0",
        )
        with zipfile.ZipFile(io.BytesIO(archive)) as z:
            for entry in z.infolist():
                name = Path(entry.filename).name
                if name in files:
                    with z.open(entry) as src, (stage / "main" / name).open("xb") as dst:
                        shutil.copyfileobj(src, dst)
        if not all((stage / "main" / f).is_file() for f in files):
            sys.exit("Incomplete Korean dictionary archive")
        (stage / "COPYING").write_bytes(fetch(
            f"{raw}/mecab-ko-dic/a8baebb2ac0fc7dc08259d7192047a69fcddf9eb/COPYING",
            "c71d239df91726fc519c6eb72d318ec65820627232b2f796219e87dcf35d0ab4",
        ))
        (stage / "LICENSE-LINDERA").write_bytes(fetch(
            f"{raw}/lindera/v{version}/LICENSE",
            "d37249886de3136db31717f15f6ade215a36fbed1c782381e38b2bf6047e8ec4",
        ))
        (stage / "NOTICE").write_text(f"""Korean dictionary compiled by Lindera {version}.
https://github.com/lindera/lindera/releases/tag/v{version}
mecab-ko-dic 2.1.1-20180720 by Yongwoon Lee and Yungho Yu, Apache License 2.0.
https://github.com/lindera/mecab-ko-dic
The training corpus and parts of the lexicon derive from the 21st Century Sejong Project.
""")
        (stage / "VERSION").write_text(version + "\n")
        (stage / "config.yml").write_text(config, encoding="utf-8")
        stage.rename(dest)
print(f"Korean dictionary ready. Set LANCE_LANGUAGE_MODEL_HOME={home}")
PY
