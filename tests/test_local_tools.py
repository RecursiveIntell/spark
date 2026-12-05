import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"


class LocalTools(unittest.TestCase):
    def test_hotkey_lifecycle(self):
        for name in ("bindings.lua", "hyprland.conf"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as workspace:
                config = Path(workspace) / "hypr"
                config.mkdir()
                path = config / name
                original = "# unrelated spark-quick-capture reminder\n"
                path.write_text(original)
                env = dict(os.environ, XDG_CONFIG_HOME=workspace, SPARK_BIN="/opt/My Spark/spark")
                def run(*args):
                    subprocess.run(["bash", SCRIPTS / "install-hotkey.sh", *args],
                                   env=env, check=True, capture_output=True)
                run()
                installed = path.read_text()
                run()
                self.assertEqual(path.read_text(), installed)
                if name.endswith(".conf"):
                    self.assertIn(" # spark-quick-capture", installed)
                    path.write_text(installed.replace(" # spark-quick-capture", " -- spark-quick-capture"))
                    run()
                    self.assertEqual(path.read_text(), installed)
                run("--remove")
                self.assertEqual(path.read_text().strip(), original.strip())

    def test_backup_publication(self):
        with tempfile.TemporaryDirectory() as workspace:
            source = Path(workspace) / "notes.db"
            dest = Path(workspace) / "backup.db"
            def backup():
                return subprocess.run(["python3", SCRIPTS / "spark-backup", dest, "--source", source],
                                      capture_output=True)
            with sqlite3.connect(source) as conn:
                conn.execute("create table notes(body text)")
                conn.execute("insert into notes values ('original')")
            self.assertEqual(backup().returncode, 0)
            self.assertEqual(dest.stat().st_mode & 0o777, 0o600)
            with sqlite3.connect(dest) as copy:
                self.assertEqual(copy.execute("select body from notes").fetchone(), ("original",))
            original = dest.read_bytes()
            self.assertNotEqual(backup().returncode, 0)
            self.assertEqual(dest.read_bytes(), original)
            dest.unlink()
            source.write_bytes(b"invalid database")
            self.assertNotEqual(backup().returncode, 0)
            self.assertFalse(dest.exists())
