import json
from pathlib import Path
import tempfile
import unittest

from unittest.mock import patch

from credits import credits

MIT_LINE = "Permission is hereby granted, free of charge"


class Notices(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.registry = Path(self.tmp.name)
        self.packages, self.nodes = [], []
        self.crate("crosstown", "MIT OR Apache-2.0", source=None)

    def tearDown(self):
        self.tmp.cleanup()

    def crate(self, name, licence, files=None, authors=(), deps=(), source="registry"):
        folder = self.registry / name
        folder.mkdir()
        for file, text in (files or {}).items():
            (folder / file).write_text(text)
        self.packages.append({"id": name, "name": name, "version": "1.0.0", "license": licence,
                              "authors": list(authors), "source": source,
                              "manifest_path": str(folder / "Cargo.toml")})
        self.nodes.append({"id": name, "deps": [{"pkg": dep, "dep_kinds": [{"kind": kind}]} for dep, kind in deps]})

    def build(self, target="aarch64-apple-darwin"):
        root = self.nodes[0]
        meta = {"packages": self.packages, "resolve": {"root": root["id"], "nodes": self.nodes}}
        with patch("credits.subprocess.run") as run:
            run.return_value.stdout = json.dumps(meta)
            return credits("0.1.0", [("Cargo.toml", target)]).decode()

    def test_only_crates_compiled_into_the_programs(self):
        self.nodes[0]["deps"] = [{"pkg": dep, "dep_kinds": [{"kind": kind}]}
                                 for dep, kind in [("shipped", None), ("tests", "dev"), ("script", "build")]]
        self.crate("shipped", "MIT", {"LICENSE": "shipped licence"}, deps=[("nested", None)])
        self.crate("nested", "ISC", {"COPYING": "nested licence"})
        self.crate("tests", "MIT", {"LICENSE": "test-only licence"})
        self.crate("script", "MIT", {"LICENSE": "build script licence"})
        text = self.build()
        self.assertIn("Rust crates\n\nnested 1.0.0 (ISC)\nshipped 1.0.0 (MIT)\n\n", text)
        self.assertIn("shipped licence", text)
        self.assertIn("nested licence", text)
        self.assertNotIn("test-only licence", text)
        self.assertNotIn("build script licence", text)
        self.assertNotIn("crosstown 1.0.0", text)

    def test_one_copy_of_each_text_names_every_crate(self):
        self.nodes[0]["deps"] = [{"pkg": name, "dep_kinds": [{"kind": None}]} for name in ("a", "b")]
        self.crate("a", "Apache-2.0", {"LICENSE-APACHE": "Apache terms\nwrapped here"})
        self.crate("b", "Apache-2.0", {"LICENSE.txt": "  Apache terms wrapped\n  here\n"})
        text = self.build()
        self.assertEqual(text.count("Apache terms"), 1)
        self.assertIn("Used by a 1.0.0, b 1.0.0\n\nApache terms\nwrapped here", text)

    def test_standard_text_when_a_crate_ships_no_licence_file(self):
        self.nodes[0]["deps"] = [{"pkg": "bare", "dep_kinds": [{"kind": None}]}]
        self.crate("bare", "Zlib OR Apache-2.0 OR MIT", authors=["Ada Example <ada@example.com>"])
        text = self.build()
        self.assertIn("Used by bare 1.0.0\n\nMIT License\n\nCopyright (c) Ada Example\n\n" + MIT_LINE, text)
        self.packages[-1]["license"] = "BSD-3-Clause"
        with self.assertRaisesRegex(ValueError, "bare 1.0.0 has no licence file"):
            self.build()

    def test_crosstown_licences_and_musl_only_for_linux(self):
        mac = self.build()
        self.assertIn("Crosstown: MIT licence", mac)
        self.assertIn("Crosstown: Apache License, Version 2.0", mac)
        self.assertIn("SIL OPEN FONT LICENSE", mac)
        self.assertIn("The Rust standard library", mac)
        self.assertNotIn("musl", mac)
        self.assertIn("statically linked with musl", self.build("x86_64-unknown-linux-musl"))


if __name__ == "__main__":
    unittest.main()
