"""Generate the embedded block catalog from the pinned mcmeta block summary."""

import argparse
import json
import re
import urllib.request
from pathlib import Path


SOURCE_COMMIT = "1b221f1ccc1c12b6f995496eab448ba56d397f0d"
SOURCE_URL = (
    "https://raw.githubusercontent.com/misode/mcmeta/"
    f"{SOURCE_COMMIT}/blocks/data.json"
)
SUMMARY_COMMITS_URL = "https://api.github.com/repos/misode/mcmeta/commits"
SUMMARY_BRANCH = "summary"
SUMMARY_PAGE_SIZE = 100
RAW_SOURCE_BASE_URL = "https://raw.githubusercontent.com/misode/mcmeta"
SUMMARY_COMMIT_SUBJECT = re.compile(r"^[^\w]*Update summary for (?P<version>\S+)$")
SUPPLEMENT_COMMIT = "c976eb3b2cfcb9f205171527dec46b266afa3ac9"
SUPPLEMENT_URL = (
    "https://raw.githubusercontent.com/misode/mcmeta/"
    f"{SUPPLEMENT_COMMIT}/blocks/data.json"
)
BLOCKSMITH_DIR = Path(__file__).resolve().parents[1]
DEFAULT_OUTPUT = BLOCKSMITH_DIR / "blocks.json"
BARE_ID = re.compile(r"^[a-z0-9_]+$")


def validate_id(block_id):
    if not isinstance(block_id, str) or not BARE_ID.fullmatch(block_id):
        raise ValueError(f"invalid bare block id: {block_id!r}")


def read_catalog(path):
    catalog = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(catalog, list) or not catalog:
        raise ValueError(f"block catalog must be a non-empty JSON array: {path}")

    entries = {}
    for index, entry in enumerate(catalog):
        if not isinstance(entry, dict) or "id" not in entry:
            raise ValueError(f"block catalog entry {index} must be an object with an id: {path}")
        block_id = entry["id"]
        validate_id(block_id)
        if block_id in entries:
            raise ValueError(f"block catalog contains duplicate IDs: {path}")
        variants = entry.get("variants")
        if "variants" in entry:
            validate_catalog_variants(block_id, variants)
        entries[block_id] = variants
    return entries


def validate_catalog_variants(block_id, variants):
    if not isinstance(variants, dict):
        raise ValueError(f"block catalog variants for {block_id!r} must be an object")
    for name, values in variants.items():
        validate_id(name)
        if not isinstance(values, list) or not values or any(not isinstance(value, str) for value in values):
            raise ValueError(f"block catalog property values for {block_id}.{name} must be a non-empty string array")


def variants_from_entry(block_id, entry):
    if not isinstance(entry, list) or len(entry) != 2:
        raise ValueError(f"mcmeta entry for {block_id!r} must be [properties, default_state]")
    raw_variants, defaults = entry
    if not isinstance(raw_variants, dict) or not isinstance(defaults, dict):
        raise ValueError(f"mcmeta entry for {block_id!r} must contain property and default-state objects")
    if set(raw_variants) != set(defaults):
        raise ValueError(f"mcmeta property/default-state keys disagree for {block_id!r}")

    variants = {}
    for name in sorted(raw_variants):
        values = raw_variants[name]
        validate_id(name)
        if not isinstance(values, list) or not values or any(not isinstance(value, str) for value in values):
            raise ValueError(f"mcmeta property values for {block_id}.{name} must be a non-empty string array")
        variants[name] = values
    if any(not isinstance(name, str) or not isinstance(value, str) for name, value in defaults.items()):
        raise ValueError(f"mcmeta default-state values for {block_id!r} must be strings")
    return variants


def build_catalog(block_ids, source, supplemental=None, catalog_variants=None):
    if not isinstance(source, dict):
        raise ValueError("mcmeta block summary must be a JSON object keyed by block ID")
    supplemental = {} if supplemental is None else supplemental
    catalog_variants = {} if catalog_variants is None else catalog_variants
    if not isinstance(supplemental, dict):
        raise ValueError("supplemental mcmeta block summary must be a JSON object keyed by block ID")
    if not isinstance(catalog_variants, dict):
        raise ValueError("catalog variants must be a JSON object keyed by block ID")
    for block_id in block_ids:
        validate_id(block_id)
    if len(block_ids) != len(set(block_ids)):
        raise ValueError("curated block ID list contains duplicates")

    all_block_ids = set(block_ids) | set(source) | set(supplemental)
    for block_id in all_block_ids:
        validate_id(block_id)

    available = {**supplemental, **source}
    missing = sorted(
        block_id
        for block_id in all_block_ids
        if block_id not in available and catalog_variants.get(block_id) is None
    )
    if missing:
        raise ValueError("curated IDs missing from pinned mcmeta sources and catalog variants: " + ", ".join(missing))

    catalog = []
    for block_id in sorted(all_block_ids):
        if block_id in available:
            variants = variants_from_entry(block_id, available[block_id])
        else:
            existing_variants = catalog_variants[block_id]
            validate_catalog_variants(block_id, existing_variants)
            variants = {name: existing_variants[name] for name in sorted(existing_variants)}
        catalog.append({"id": block_id, "variants": variants})
    return catalog


def fetch_source(url):
    request = urllib.request.Request(url, headers={"User-Agent": "MinecraftBuildHarness catalog generator"})
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)


def find_summary_commit(version):
    if not version or version.strip() != version:
        raise ValueError("Minecraft version must be a non-empty value without surrounding whitespace")

    page = 1
    while True:
        url = f"{SUMMARY_COMMITS_URL}?sha={SUMMARY_BRANCH}&per_page={SUMMARY_PAGE_SIZE}&page={page}"
        request = urllib.request.Request(
            url,
            headers={"User-Agent": "MinecraftBuildHarness catalog generator"},
        )
        with urllib.request.urlopen(request, timeout=30) as response:
            commits = json.load(response)
        if not isinstance(commits, list):
            raise ValueError("GitHub summary commit response must be a JSON array")

        for entry in commits:
            if not isinstance(entry, dict) or not isinstance(entry.get("commit"), dict):
                raise ValueError("GitHub summary commit response contains an invalid entry")
            commit = entry["commit"]
            message = commit.get("message")
            sha = entry.get("sha")
            if not isinstance(message, str) or not isinstance(sha, str):
                raise ValueError("GitHub summary commit response contains an invalid message or SHA")
            lines = message.splitlines()
            if not lines:
                raise ValueError("GitHub summary commit response contains an empty message")
            subject = lines[0]
            match = SUMMARY_COMMIT_SUBJECT.fullmatch(subject)
            if match and match.group("version") == version:
                return sha

        if len(commits) < SUMMARY_PAGE_SIZE:
            break
        page += 1

    raise ValueError(f"no mcmeta summary commit found for Minecraft version {version!r}")


def serialize_catalog(catalog):
    return json.dumps(catalog, indent=2, ensure_ascii=False) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mc-version",
        help="generate from the mcmeta summary-branch commit for this exact Minecraft version",
    )
    parser.add_argument("--source", type=Path, help="use a local mcmeta blocks/data.json instead of downloading it")
    parser.add_argument("--supplement", type=Path, help="use a local later-version mcmeta blocks/data.json")
    parser.add_argument(
        "--catalog",
        type=Path,
        help="retain IDs and fallback variants from this catalog (defaults to blocks.json; unavailable with --mc-version)",
    )
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--check", action="store_true", help="fail if the output file is not current")
    args = parser.parse_args()

    try:
        if args.mc_version is not None:
            if args.source or args.supplement or args.catalog:
                raise ValueError("--mc-version cannot be combined with --source, --supplement, or --catalog")
            commit = find_summary_commit(args.mc_version)
            source_url = f"{RAW_SOURCE_BASE_URL}/{commit}/blocks/data.json"
            catalog = build_catalog([], fetch_source(source_url))
        else:
            catalog_path = args.catalog or DEFAULT_OUTPUT
            entries = read_catalog(catalog_path)
            source = json.loads(args.source.read_text(encoding="utf-8")) if args.source else fetch_source(SOURCE_URL)
            supplemental = (
                json.loads(args.supplement.read_text(encoding="utf-8"))
                if args.supplement
                else fetch_source(SUPPLEMENT_URL)
            )
            catalog = build_catalog(list(entries), source, supplemental, entries)
        output = serialize_catalog(catalog)
        if args.check:
            if args.output.read_text(encoding="utf-8") != output:
                raise ValueError(f"{args.output} is not current; rerun the generator")
            print(f"Verified {len(catalog)} blocks in {args.output}")
        else:
            args.output.write_text(output, encoding="utf-8")
            print(f"Wrote {len(catalog)} blocks to {args.output}")
        return 0
    except (OSError, ValueError, json.JSONDecodeError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())