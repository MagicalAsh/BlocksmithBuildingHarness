import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.parse import parse_qs, urlparse

from generate_blocks import DEFAULT_OUTPUT, build_catalog, find_summary_commit, main, serialize_catalog


GENERATOR = Path(__file__).with_name("generate_blocks.py")


class BuildCatalogTests(unittest.TestCase):
    def test_default_output_is_world_manager_catalog(self):
        self.assertEqual(DEFAULT_OUTPUT, Path(__file__).resolve().parents[1] / "blocks.json")

    def test_builds_stateful_and_stateless_entries_with_string_values(self):
        source = {
            "oak_stairs": [
                {"facing": ["north", "east"], "half": ["bottom", "top"]},
                {"facing": "north", "half": "bottom"},
            ],
            "stone": [{}, {}],
        }

        catalog = build_catalog(["stone", "oak_stairs"], source)

        self.assertEqual(catalog[0]["id"], "oak_stairs")
        self.assertEqual(catalog[0]["variants"]["facing"], ["north", "east"])
        self.assertEqual(catalog[0]["variants"]["half"], ["bottom", "top"])
        self.assertEqual(catalog[1], {"id": "stone", "variants": {}})
        self.assertEqual(json.loads(json.dumps(catalog)), catalog)

    def test_output_is_deterministic_for_id_order(self):
        source = {
            "z_block": [{"z_state": ["1", "0"], "a_state": ["b", "a"]}, {"z_state": "1", "a_state": "b"}],
            "a_block": [{}, {}],
        }

        first = build_catalog(["z_block", "a_block"], source)
        second = build_catalog(["a_block", "z_block"], source)

        self.assertEqual(first, second)
        self.assertEqual(serialize_catalog(first), serialize_catalog(second))
        self.assertEqual(list(first[1]["variants"]), ["a_state", "z_state"])

    def test_rejects_invalid_source_and_missing_curated_ids(self):
        with self.assertRaisesRegex(ValueError, "must be a JSON object"):
            build_catalog(["stone"], [])
        with self.assertRaisesRegex(ValueError, "missing from pinned mcmeta sources and catalog variants: missing_block"):
            build_catalog(["missing_block"], {})
        with self.assertRaisesRegex(ValueError, "non-empty string array"):
            build_catalog(["oak_stairs"], {"oak_stairs": [{"facing": [True]}, {"facing": "north"}]})

    def test_preserves_catalog_variants_for_source_absent_ids(self):
        existing = {"legacy_slab": {"type": ["bottom", "top", "double"]}, "non_block": {}}

        catalog = build_catalog(["legacy_slab", "non_block"], {}, catalog_variants=existing)

        self.assertEqual(catalog[0]["variants"], existing["legacy_slab"])
        self.assertEqual(catalog[1]["variants"], {})
        with self.assertRaisesRegex(ValueError, "missing from pinned mcmeta sources and catalog variants"):
            build_catalog(["legacy_slab"], {}, catalog_variants={"legacy_slab": None})
        with self.assertRaisesRegex(ValueError, "non-empty string array"):
            build_catalog(["legacy_slab"], {}, catalog_variants={"legacy_slab": {"type": [True]}})

    def test_source_metadata_takes_precedence_over_catalog_variants(self):
        source = {"stone": [{"shape": ["new"]}, {"shape": "new"}]}

        catalog = build_catalog(["stone"], source, catalog_variants={"stone": {"shape": ["old"]}})

        self.assertEqual(catalog[0]["variants"], {"shape": ["new"]})

    def test_build_catalog_includes_all_source_ids_and_preserves_catalog_only_ids(self):
        source = {
            "stone_bricks": [{}, {}],
            "shared_block": [{"shape": ["primary"]}, {"shape": "primary"}],
        }
        supplemental = {
            "supplemental_block": [{}, {}],
            "shared_block": [{"shape": ["supplement"]}, {"shape": "supplement"}],
        }

        catalog = build_catalog(
            ["legacy_block"],
            source,
            supplemental,
            catalog_variants={"legacy_block": {}},
        )

        self.assertEqual([entry["id"] for entry in catalog], [
            "legacy_block",
            "shared_block",
            "stone_bricks",
            "supplemental_block",
        ])
        self.assertEqual(catalog[1]["variants"], {"shape": ["primary"]})
        self.assertEqual(catalog[2]["variants"], {})

    def test_build_catalog_rejects_invalid_discovered_ids(self):
        with self.assertRaisesRegex(ValueError, "invalid bare block id: 'bad-id'"):
            build_catalog([], {"bad-id": [{}, {}]})

    def test_find_summary_commit_paginates_and_matches_the_exact_version(self):
        first_page = [
            {"sha": f"other-{index}", "commit": {"message": f"🚀 Update summary for unrelated-{index}"}}
            for index in range(100)
        ]
        second_page = [
            {"sha": "partial-match", "commit": {"message": "🚀 Update summary for 1.21.40"}},
            {"sha": "selected-commit", "commit": {"message": "🚀 Update summary for 1.21.4\nCommit details"}},
        ]

        with patch(
            "generate_blocks.urllib.request.urlopen",
            side_effect=[
                io.BytesIO(json.dumps(first_page).encode("utf-8")),
                io.BytesIO(json.dumps(second_page).encode("utf-8")),
            ],
        ) as urlopen:
            self.assertEqual(find_summary_commit("1.21.4"), "selected-commit")

        pages = [parse_qs(urlparse(call.args[0].full_url).query)["page"][0] for call in urlopen.call_args_list]
        self.assertEqual(pages, ["1", "2"])

    def test_find_summary_commit_rejects_missing_versions(self):
        commits = [{"sha": "other", "commit": {"message": "🚀 Update summary for 1.21.40"}}]

        with patch(
            "generate_blocks.urllib.request.urlopen",
            return_value=io.BytesIO(json.dumps(commits).encode("utf-8")),
        ):
            with self.assertRaisesRegex(ValueError, "no mcmeta summary commit found.*1.21.4"):
                find_summary_commit("1.21.4")

    def test_cli_mc_version_generates_only_the_selected_summary(self):
        source = {"version_only_block": [{}, {}], "another_version_block": [{}, {}]}
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "blocks.json"
            arguments = [str(GENERATOR), "--mc-version", "1.21.4", "--output", str(output)]
            with (
                patch.object(sys, "argv", arguments),
                patch("generate_blocks.find_summary_commit", return_value="selected-commit"),
                patch("generate_blocks.fetch_source", return_value=source) as fetch_source,
            ):
                self.assertEqual(main(), 0)

            generated = json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual(
                [entry["id"] for entry in generated],
                ["another_version_block", "version_only_block"],
            )
            self.assertEqual(
                fetch_source.call_args.args[0],
                "https://raw.githubusercontent.com/misode/mcmeta/selected-commit/blocks/data.json",
            )

    def test_cli_mc_version_rejects_source_overrides(self):
        result = self.run_generator("--mc-version", "1.21.4", "--source", "unused.json")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--mc-version cannot be combined with --source", result.stderr)

    def run_generator(self, *args):
        return subprocess.run(
            [sys.executable, str(GENERATOR), *(str(arg) for arg in args)],
            capture_output=True,
            text=True,
            check=False,
        )

    def write_cli_fixtures(self, directory):
        directory = Path(directory)
        source = directory / "source.json"
        supplement = directory / "supplement.json"
        source.write_text(
            json.dumps(
                {
                    "oak_stairs": [
                        {"facing": ["north", "east"]},
                        {"facing": "north"},
                    ],
                    "stone": [{}, {}],
                    "stone_bricks": [{}, {}],
                }
            ),
            encoding="utf-8",
        )
        supplement.write_text("{}", encoding="utf-8")
        return ["--source", source, "--supplement", supplement]

    def test_cli_regenerates_same_catalog_and_checks_it(self):
        with tempfile.TemporaryDirectory() as directory:
            catalog = Path(directory) / "blocks.json"
            catalog.write_text(
                '[{"id":"oak_stairs"},{"id":"stone"},{"id":"legacy","variants":{"type":["top"]}}]',
                encoding="utf-8",
            )
            args = self.write_cli_fixtures(directory)

            result = self.run_generator(*args, "--catalog", catalog, "--output", catalog)

            self.assertEqual(result.returncode, 0, result.stderr)
            generated = json.loads(catalog.read_text(encoding="utf-8"))
            self.assertEqual(
                [entry["id"] for entry in generated],
                ["legacy", "oak_stairs", "stone", "stone_bricks"],
            )
            self.assertEqual(generated[0]["variants"], {"type": ["top"]})
            self.assertEqual(generated[1]["variants"]["facing"], ["north", "east"])
            self.assertEqual(generated[2], {"id": "stone", "variants": {}})
            self.assertEqual(generated[3], {"id": "stone_bricks", "variants": {}})

            check = self.run_generator(*args, "--catalog", catalog, "--output", catalog, "--check")

            self.assertEqual(check.returncode, 0, check.stderr)
            self.assertIn("Verified 4 blocks", check.stdout)

    def test_cli_supports_an_alternate_output_and_detects_stale_output(self):
        with tempfile.TemporaryDirectory() as directory:
            catalog = Path(directory) / "catalog.json"
            output = Path(directory) / "generated.json"
            catalog_text = '[{"id":"oak_stairs"},{"id":"stone"}]'
            catalog.write_text(catalog_text, encoding="utf-8")
            args = self.write_cli_fixtures(directory)

            generated = self.run_generator(*args, "--catalog", catalog, "--output", output)

            self.assertEqual(generated.returncode, 0, generated.stderr)
            self.assertEqual(catalog.read_text(encoding="utf-8"), catalog_text)
            output.write_text("[]", encoding="utf-8")
            stale = self.run_generator(*args, "--catalog", catalog, "--output", output, "--check")

            self.assertNotEqual(stale.returncode, 0)
            self.assertIn("is not current", stale.stderr)

    def test_cli_rejects_invalid_catalog_without_overwriting_output(self):
        invalid_catalogs = [
            "not json",
            "[]",
            "[{}]",
            '[{"id":"Not Valid"}]',
            '[{"id":"stone"},{"id":"stone"}]',
            '[{"id":"stone","variants":[]}]',
            '[{"id":"stone","variants":{"facing":[true]}}]',
        ]
        with tempfile.TemporaryDirectory() as directory:
            catalog = Path(directory) / "catalog.json"
            output = Path(directory) / "output.json"
            output.write_text("preserve this", encoding="utf-8")
            args = self.write_cli_fixtures(directory)

            for content in invalid_catalogs:
                with self.subTest(content=content):
                    catalog.write_text(content, encoding="utf-8")
                    result = self.run_generator(*args, "--catalog", catalog, "--output", output)

                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(output.read_text(encoding="utf-8"), "preserve this")


if __name__ == "__main__":
    unittest.main()