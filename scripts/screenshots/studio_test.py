"""riley's home matches the README picture; the portfolio and site scripts
clean up and name only what the home holds."""

import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location(
    "studio_home", SCRIPTS / "studio_home.py")
HOME = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(HOME)
GB = 10**9
DAY = 86_400

# Each top-level folder of the README picture, in GB, read off its tiles.
README_FOLDERS = {
    "Projects": 185, ".codex": 67, "Movies": 62, "models": 59,
    "Pictures": 48, "Dropbox": 32, ".cache": 69, "Library": 55,
    "Downloads": 27, ".rustup": 15, ".pnpm-store": 13, "Documents": 16,
    ".cargo": 9, ".Trash": 7, ".bun": 5, ".claude": 4,
}


SITE = SCRIPTS.parent / "site"


def scenarios(folder=SCRIPTS / "portfolio"):
    return {path.name: json.loads(path.read_text())
            for path in sorted(folder.glob("*.json"))}


def site_scenarios():
    return scenarios(SITE / "scenarios")


def setup_paths(scenario, kind):
    return [step["state"]["path"] for step in scenario["steps"]
            if step["op"] == "setup" and step["state"]["type"] == kind]


def bytes_below(entries, folder):
    return sum(contents for rel, contents, _ in entries
               if isinstance(contents, int) and rel.startswith(folder + "/"))


class PlanTests(unittest.TestCase):
    def setUp(self):
        self.entries = HOME.plan()

    def test_folders_match_the_readme_picture(self):
        totals = {}
        for rel, contents, _ in self.entries:
            if isinstance(contents, int):
                top = rel.split("/")[0]
                totals[top] = totals.get(top, 0) + contents
        self.assertEqual(totals, {name: gb * GB
                                  for name, gb in README_FOLDERS.items()})
        self.assertEqual(sum(totals.values()), 673 * GB)

    def test_the_same_seed_lists_the_same_files(self):
        self.assertEqual(self.entries, HOME.plan())
        self.assertNotEqual(self.entries, HOME.plan(seed=HOME.SEED + 1))

    def test_paths_stay_below_home_and_are_unique(self):
        paths = [rel for rel, _, _ in self.entries]
        self.assertEqual(len(paths), len(set(paths)))
        for rel in paths:
            self.assertFalse(rel.startswith("/"), rel)
            for part in rel.split("/"):
                self.assertNotIn(part, ("", ".", ".."), rel)

    def test_every_scenario_names_a_folder_of_the_home(self):
        # A renamed fixture folder must fail here, not as a refused setup
        # step halfway through a render.
        named = 0
        # Keyed by folder too: a site scenario named like a portfolio one
        # must not hide it from this check.
        every = {**{f"portfolio/{n}": v for n, v in scenarios().items()},
                 **{f"site/{n}": v for n, v in site_scenarios().items()}}
        for name, scenario in every.items():
            for step in scenario["steps"]:
                path = step.get("state", {}).get("path")
                if path is not None:
                    named += 1
                    self.assertGreater(bytes_below(self.entries, path), 0,
                                       f"{name}: {path}")
        self.assertGreater(named, 0)

    def test_the_person_marks_stay_under_the_removal_limit(self):
        # The limit counts the whole marked list: past 5% of the disk, the
        # next mark is refused and the scenario fails. APFS keeps a little
        # of the 1 TB image, so allow 1% for it.
        marks = setup_paths(scenarios()["02-review.json"], "mark")
        for a in marks:
            for b in marks:
                self.assertFalse(a != b and b.startswith(a + "/"), (a, b))
        marked = sum(bytes_below(self.entries, path) for path in marks)
        self.assertLess(marked, 0.05 * 0.99 * 10**12)

    def test_the_agent_asks_past_the_limit(self):
        # That is the state the picture shows: waiting for the person.
        marks = setup_paths(scenarios()["03-agent-request.json"], "agent_mark")
        asked = sum(bytes_below(self.entries, path) for path in marks)
        self.assertGreater(asked, 0.05 * 10**12)

    def test_the_image_holds_one_decimal_terabyte(self):
        script = (SCRIPTS / "studio.sh").read_text()
        sectors = int(re.search(r"-size (\d+)b ", script)[1])
        self.assertEqual(sectors * 512, 10**12)

    def test_every_portfolio_shot_is_light_2x_and_apparent(self):
        captures = []
        for name, scenario in scenarios().items():
            self.assertEqual(scenario["theme"], "flexoki_light", name)
            self.assertTrue(scenario["apparent_size"], name)
            # 16:10, 3456 pixels wide at 2x.
            self.assertEqual(scenario["size"], [1728, 1080], name)
            captures += [step["name"] for step in scenario["steps"]
                         if step["op"] == "capture"]
        self.assertEqual(sorted(captures), [
            "01-treemap.png", "02-review.png", "03-agent-request.png",
            "04-chooser.png", "05-treemap-suggestion.png"])


class SiteTests(unittest.TestCase):
    """The product pages' shots: scripts/site/screenshots.sh."""

    def setUp(self):
        self.entries = HOME.plan()
        self.script = (SITE / "screenshots.sh").read_text()

    def marked(self, scenario, kind):
        return sum(bytes_below(self.entries, path)
                   for path in setup_paths(site_scenarios()[scenario], kind))

    def test_every_site_shot_is_marketing_2x_and_apparent(self):
        # Marketing: Settings must never show this checkout's build.
        for name, scenario in site_scenarios().items():
            self.assertTrue(scenario.get("marketing"), name)
            self.assertTrue(scenario["apparent_size"], name)
            # 16:10, 3200 pixels wide at 2x, resized to 2400 for the pages.
            # screenshots.sh's crops assume this size.
            self.assertEqual(scenario["size"], [1600, 1000], name)

    def test_the_script_publishes_every_capture_and_no_other(self):
        # A capture the script does not convert would never reach the
        # pages; a name it converts but no scenario captures fails late.
        captures = {step["name"].removesuffix(".png")
                    for scenario in site_scenarios().values()
                    for step in scenario["steps"] if step["op"] == "capture"}
        shots = set(re.search(r"for shot in ([^;]+); do",
                              self.script)[1].replace("\\\n", " ").split())
        # The rest are published as crops.
        # One command, continued over lines with a backslash, not a later
        # command's -crop.
        shots |= set(re.findall(
            r'magick "\$work/([a-z-]+)\.png"(?:[^\n]|\\\n)*?-crop',
            self.script))
        self.assertEqual(shots, captures)

    def test_marks_stay_under_the_limit_except_the_agents_request(self):
        # Past 5% the next mark is refused and the render fails; allow 1%
        # of the 1 TB image for APFS's own use.
        limit = 0.05 * 0.99 * 10**12
        self.assertLess(self.marked("review.json", "mark"), limit)
        self.assertLess(self.marked("agent.json", "agent_mark"), limit)
        # That picture is the request waiting for the person.
        self.assertGreater(
            self.marked("agent-request.json", "agent_mark"), 0.05 * 10**12)

    def test_an_agent_connects_before_it_marks(self):
        for name, scenario in site_scenarios().items():
            kinds = [step["state"]["type"] for step in scenario["steps"]
                     if step["op"] == "setup"]
            if "agent_mark" in kinds:
                self.assertIn("agent", kinds[:kinds.index("agent_mark")],
                              name)


class WriteTests(unittest.TestCase):
    def test_writes_sparse_files_aged_from_now(self):
        now = 1_800_000_000
        entries = [("a/b/big.bin", 5 * GB, 3), ("a/note.txt", "hi\n", 1)]
        with tempfile.TemporaryDirectory() as directory:
            home = os.path.join(directory, "riley")
            os.mkdir(home)
            self.assertEqual(HOME.write(home, entries, now), (2, 2))
            big = os.stat(os.path.join(home, "a/b/big.bin"))
            self.assertEqual(big.st_size, 5 * GB)
            # Sparse: the length is apparent, the blocks are not there.
            self.assertLess(big.st_blocks * 512, 1 << 20)
            self.assertEqual(
                Path(home, "a/note.txt").read_text(), "hi\n")

            def mtime(rel):
                return int(os.stat(os.path.join(home, rel)).st_mtime)
            self.assertEqual(mtime("a/b/big.bin"), now - 3 * DAY)
            # A folder is as new as its newest entry.
            self.assertEqual(mtime("a/b"), now - 3 * DAY)
            self.assertEqual(mtime("a"), now - 1 * DAY)

    def test_refuses_an_entry_outside_home_before_writing_it(self):
        with tempfile.TemporaryDirectory() as directory:
            home = os.path.join(directory, "riley")
            os.mkdir(home)
            with self.assertRaises(ValueError):
                HOME.write(home, [("../outside.bin", GB, 1)], 0)
            self.assertFalse(os.path.exists(
                os.path.join(directory, "outside.bin")))
            self.assertEqual(HOME.write(home, [], 0), (0, 0))

    def test_home_spelled_with_a_trailing_slash_is_the_same_home(self):
        now = 1_800_000_000
        entries = [("a/f.bin", GB, 2)]
        with tempfile.TemporaryDirectory() as directory:
            home = os.path.join(directory, "riley")
            os.mkdir(home)
            self.assertEqual(HOME.write(home + "/", entries, now), (1, 1))
            # The home folder itself is as new as its newest entry too.
            self.assertEqual(int(os.stat(home).st_mtime), now - 2 * DAY)


def fake_tools(root, tools):
    fake = root / "bin"
    fake.mkdir()
    for name, body in tools.items():
        path = fake / name
        path.write_text(f"#!/bin/bash\n{body}\n")
        path.chmod(0o755)
    return fake


class StudioTests(unittest.TestCase):
    def test_detaches_after_success_command_failure_and_fill_failure(self):
        if Path("/Volumes/Studio").exists():
            self.skipTest("a real Studio volume belongs to somebody else")
        # The command checks it was given riley's home on the image.
        sees_root = 'test "$PWRDISK_FIXTURE_ROOT" = /Volumes/Studio/riley'
        for command, fill_status, expected in ((sees_root, 0, 0),
                                                ("false", 0, 1),
                                                (sees_root, 1, 1)):
            with self.subTest(command=command, fill_status=fill_status), \
                    tempfile.TemporaryDirectory() as d:
                root = Path(d)
                log = root / "calls"
                fake = fake_tools(root, {
                    "uname": "echo Darwin",
                    "hdiutil": 'echo "$*" >> "$SHOT_TEST_LOG"',
                    "mkdir": ":",
                    "python3": f"exit {fill_status}",
                })
                env = dict(os.environ, PATH=f"{fake}:{os.environ['PATH']}",
                           TMPDIR=str(root), SHOT_TEST_LOG=str(log))
                result = subprocess.run(
                    ["bash", str(SCRIPTS / "studio.sh"),
                     "bash", "-c", command],
                    env=env, capture_output=True, check=False)
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertTrue(
                    log.read_text().endswith("detach /Volumes/Studio\n"))
                self.assertEqual(list(root.glob("pwrdisk-studio.*")), [])


class RoutingTests(unittest.TestCase):
    def copy(self, root, names, stubs):
        scripts = root / "scripts/screenshots"
        scripts.mkdir(parents=True)
        for name in names:
            shutil.copy(SCRIPTS / name, scripts / name)
        for name, body in stubs.items():
            (scripts / name).write_text(f"#!/bin/bash\n{body}\n")
        for path in scripts.iterdir():
            path.chmod(0o755)
        return scripts

    def test_portfolio_renders_every_scenario_on_the_studio_image(self):
        for root_env, via_studio in ((None, True),
                                     ("/Volumes/Fixtures/Demo", True),
                                     ("/Volumes/Studio/riley", False)):
            with self.subTest(root=root_env), tempfile.TemporaryDirectory() as d:
                root = Path(d)
                log = root / "calls"
                scripts = self.copy(root, ["portfolio.sh"], {
                    # studio.sh's contract: run the command on riley's home.
                    "studio.sh": 'echo studio >> "$SHOT_TEST_LOG"\n'
                                 'PWRDISK_FIXTURE_ROOT=/Volumes/Studio/riley '
                                 'exec "$@"',
                    "render.sh": 'echo "render $*" >> "$SHOT_TEST_LOG"',
                })
                shutil.copytree(SCRIPTS / "portfolio", scripts / "portfolio")
                fake = fake_tools(root, {"uname": "echo Darwin"})
                env = dict(os.environ, PATH=f"{fake}:{os.environ['PATH']}",
                           SHOT_TEST_LOG=str(log))
                env.pop("PWRDISK_FIXTURE_ROOT", None)
                if root_env:
                    env["PWRDISK_FIXTURE_ROOT"] = root_env
                result = subprocess.run(
                    ["bash", str(scripts / "portfolio.sh"), "out"],
                    env=env, capture_output=True, text=True, check=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = log.read_text().splitlines()
                self.assertEqual(calls[0] == "studio", via_studio, calls)
                expected = " ".join(
                    str(scripts / "portfolio" / name)
                    for name in sorted(scenarios())) + " out"
                self.assertEqual(calls[-1], f"render {expected}")

    def test_render_refuses_a_missing_scenario_before_building(self):
        # pair.sh's argument order given to render.sh: the output directory
        # would be read as a scenario and the ref made into a folder.
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            log = root / "calls"
            log.write_text("")
            scripts = self.copy(root, ["render.sh"], {})
            (root / "a.json").write_text("{}")
            fake = fake_tools(root, {
                "uname": "echo Darwin",
                "cargo": 'echo "cargo $1" >> "$SHOT_TEST_LOG"',
            })
            env = dict(os.environ, PATH=f"{fake}:{os.environ['PATH']}",
                       SHOT_TEST_LOG=str(log),
                       PWRDISK_FIXTURE_ROOT="/Volumes/Studio/riley",
                       CARGO_TARGET_DIR=str(root / "target"))
            result = subprocess.run(
                ["bash", str(scripts / "render.sh"), "a.json", "shots",
                 "origin/main"],
                cwd=root, env=env, capture_output=True, text=True,
                check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(log.read_text(), "")
            self.assertFalse((root / "origin").exists())

    def test_render_builds_once_for_several_scenarios(self):
        with tempfile.TemporaryDirectory() as d:
            # Resolved, as the script's `pwd` sees it: /var is a symlink to
            # /private/var on macOS.
            root = Path(d).resolve()
            log = root / "calls"
            scripts = self.copy(root, ["render.sh"], {})
            (root / "a.json").write_text("{}")
            (root / "b.json").write_text("{}")
            fake = fake_tools(root, {
                "uname": "echo Darwin",
                # Each build writes a binary that logs what it renders.
                "cargo": 'echo "cargo $1" >> "$SHOT_TEST_LOG"\n'
                         'mkdir -p "$CARGO_TARGET_DIR/debug"\n'
                         'printf \'#!/bin/bash\\necho "pwrdisk $*" >> '
                         '"$SHOT_TEST_LOG"\\n\' '
                         '> "$CARGO_TARGET_DIR/debug/pwrdisk"\n'
                         'chmod +x "$CARGO_TARGET_DIR/debug/pwrdisk"',
            })
            env = dict(os.environ, PATH=f"{fake}:{os.environ['PATH']}",
                       SHOT_TEST_LOG=str(log),
                       PWRDISK_FIXTURE_ROOT="/Volumes/Studio/riley",
                       CARGO_TARGET_DIR=str(root / "target"))
            result = subprocess.run(
                ["bash", str(scripts / "render.sh"), str(root / "a.json"),
                 "b.json", str(root / "out")],
                cwd=root, env=env, capture_output=True, text=True,
                check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            out = root / "out"
            self.assertEqual(log.read_text().splitlines(), [
                "cargo clean",
                "cargo build",
                f"pwrdisk offscreen-screenshots {root}/a.json "
                f"/Volumes/Studio/riley {out}",
                f"pwrdisk offscreen-screenshots {root}/b.json "
                f"/Volumes/Studio/riley {out}",
            ])


if __name__ == "__main__":
    unittest.main()
