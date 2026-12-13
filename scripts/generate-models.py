#!/usr/bin/env python3
"""Generate Vanora's Pi-compatible chat model catalog from models.dev.

Pi's packages/ai/catalog/generate.ts maps models.dev entries using provider
defaults. The checked-in Vanora catalog comes from Pi's published snapshot.
Merge that snapshot to retain Pi-specific fields when refreshing upstream data.
"""

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timezone
from decimal import Decimal
import hashlib
import json
from pathlib import Path
import re
import sys
from urllib.request import Request, urlopen

SOURCE = "https://models.dev/api.json"
MINIMUM_MODELS = 100
RUNTIME_DIR = Path(__file__).resolve().parents[1] / "crates/vanora-core/src/runtime"


def provider_defaults():
    """Return each chat provider's preferred API and optional fixed endpoint."""
    # Keep these defaults in sync with provider/catalog.rs when providers change.
    path = RUNTIME_DIR / "provider/chat-generation-defaults.json"
    return json.loads(path.read_bytes())


def read_bundled_catalog():
    """Return the pinned manifest and the original entries in runtime order."""
    directory = RUNTIME_DIR / "model_catalog"
    manifest = json.loads((directory / "pi-catalog-manifest.json").read_bytes())
    catalog = json.loads((directory / f"pi-catalog-{manifest['revision']}.json").read_bytes())
    type_order = {"chat": 0, "image": 1, "classifier": 2}
    for models in catalog.values():
        models.sort(key=lambda model: (type_order[model.get("type", "chat")], model["id"]))
    return manifest, catalog


def object_or_empty(value):
    return value if isinstance(value, dict) else {}


def capability(source, field, nested_field, default):
    value = source.get(field)
    if not isinstance(value, bool):
        capabilities = object_or_empty(source.get("capabilities"))
        value = object_or_empty(capabilities.get(nested_field)).get("supported")
    return value if isinstance(value, bool) else default


def update_model(model, source):
    name = source.get("name")
    if isinstance(name, str) and name:
        model["name"] = name
    model["reasoning"] = capability(source, "reasoning", "reasoning", False)
    inputs = object_or_empty(source.get("modalities")).get("input")
    image = isinstance(inputs, list) and any(
        isinstance(item, str) and (item == "image" or item.startswith("image/"))
        for item in inputs
    )
    model["input"] = ["text", "image"] if image else ["text"]

    upstream_cost = source.get("cost")
    if isinstance(upstream_cost, dict):
        cost = {}
        for key, field in (("input", "input"), ("output", "output"),
                           ("cacheRead", "cache_read"), ("cacheWrite", "cache_write")):
            price = upstream_cost.get(field)
            cost[key] = float(price) if type(price) in (int, float) else 0.0
        previous = object_or_empty(model.get("cost"))
        if "tiers" in previous:
            cost["tiers"] = previous["tiers"]
        model["cost"] = cost

    limits = object_or_empty(source.get("limit"))
    for field, key in (("context", "contextWindow"), ("output", "maxTokens")):
        value = limits.get(field)
        if type(value) is int and 0 <= value < 2**64:
            model[key] = value
    model["type"] = "chat"


def generate(upstream, existing, strict):
    result = {}
    skipped_providers = []
    skipped_models = 0
    for provider, (api, endpoint) in provider_defaults().items():
        models = object_or_empty(upstream.get(provider)).get("models")
        previous = existing.get(provider)
        if strict and not isinstance(models, dict) and not isinstance(previous, list):
            raise ValueError(f'models.dev has no models for provider "{provider}"')
        records = {}
        if isinstance(previous, list):
            for model in previous:
                if isinstance(model, dict) and isinstance(model.get("id"), str):
                    records[model["id"]] = model.copy()
        for model_id, entry in object_or_empty(models).items():
            source = object_or_empty(entry)
            kind = source.get("type")
            if ((isinstance(kind, str) and kind != "chat")
                    or not capability(source, "tool_call", "tools", True)):
                skipped_models += 1
                continue
            if model_id not in records:
                if endpoint is None:
                    skipped_models += 1
                    continue
                records[model_id] = {
                    "id": model_id, "name": model_id, "api": api,
                    "provider": provider, "baseUrl": endpoint,
                }
            update_model(records[model_id], source)
        if records:
            result[provider] = [records[key] for key in sorted(records)]
        elif strict:
            raise ValueError(f'no models could be generated for provider "{provider}"')
        else:
            skipped_providers.append(provider)

    count = sum(map(len, result.values()))
    if strict and count < MINIMUM_MODELS:
        raise ValueError(f"refusing to write {count} models; expected at least {MINIMUM_MODELS}")
    return dict(sorted(result.items())), skipped_providers, skipped_models


def json_bytes(data, *, pretty=False):
    options = {"indent": 2} if pretty else {"separators": (",", ":")}
    text = json.dumps(data, ensure_ascii=False, allow_nan=False, **options)
    # Bundle revisions hash the exact JSON bytes. serde_json writes small prices
    # as 0.00001 or 1e-6, whereas Python writes 1e-05 or 1e-06.
    if "e-0" in text:
        def small_exponent(match):
            token = match[0]
            if token.startswith('"'):
                return token
            if token.endswith("e-05"):
                return format(Decimal(token), "f")
            return token.replace("e-0", "e-")

        # Match whole quoted strings first so model IDs and other text stay exact.
        text = re.sub(r'"(?:[^"\\]|\\.)*"|-?\d+(?:\.\d+)?e-0[5-9]\b', small_exponent, text)
    return text.encode("utf-8")


def write_json(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(json_bytes(data, pretty=True))


def write_bundle(directory, generated, bundled, previous_manifest):
    catalog = {provider: models.copy() for provider, models in generated.items()}
    for kind in ("image", "classifier"):
        for provider in sorted(bundled):
            for model in bundled[provider]:
                if model.get("type") == kind:
                    catalog.setdefault(provider, []).append(model)

    payload = json_bytes(catalog)
    digest = hashlib.sha256(payload).hexdigest()
    revision = f"sha256-{digest}"
    filename = f"pi-catalog-{revision}.json"
    directory.mkdir(parents=True, exist_ok=True)
    (directory / filename).write_bytes(payload)

    model_counts = Counter()
    api_counts = defaultdict(Counter)
    provider_counts = {}
    for provider, models in catalog.items():
        counts = Counter()
        for model in models:
            kind = model.get("type")
            if not isinstance(kind, str):
                kind = "chat"
            api = model.get("api")
            counts[kind] += 1
            model_counts[kind] += 1
            api_counts[kind][api if isinstance(api, str) else "unknown"] += 1
        provider_counts[provider] = counts

    manifest = {
        "source": f"{SOURCE} (generated; image and classifier entries from the previous bundled catalog)",
        "revision": revision,
        "sha256": digest,
        "lastModified": previous_manifest.get("lastModified", "Thu, 01 Jan 1970 00:00:00 GMT"),
        "retrievedOn": datetime.now(timezone.utc).date().isoformat(),
        "payloadBytes": len(payload),
        "providerCount": len(catalog),
        "totalModelCount": sum(model_counts.values()),
        "modelCounts": model_counts,
        "apiCounts": {kind: dict(sorted(counts.items())) for kind, counts in sorted(api_counts.items())},
        "providerModelCounts": provider_counts,
    }
    manifest_path = directory / "pi-catalog-manifest.json"
    write_json(manifest_path, manifest)
    print(f"wrote bundle {directory / filename} · {manifest_path} · "
          f"update include_str! in runtime/model_catalog/mod.rs to {filename}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", default=SOURCE, help="models.dev JSON file or URL")
    parser.add_argument("--output", type=Path, default=Path("target/models-dev.generated.json"))
    merge = parser.add_mutually_exclusive_group()
    merge.add_argument("--merge", type=Path, help="existing Pi catalog to merge")
    merge.add_argument("--merge-bundled", action="store_true", help="merge bundled chat models")
    parser.add_argument("--bundle", type=Path, help="write a revisioned catalog and manifest here")
    parser.add_argument("--strict", action="store_true", help="require complete provider coverage")
    args = parser.parse_args()

    if args.input.startswith(("http://", "https://")):
        request = Request(args.input, headers={"Accept": "application/json"})
        with urlopen(request, timeout=120) as response:
            upstream = json.load(response)
    else:
        upstream = json.loads(Path(args.input).read_bytes())

    manifest, bundled = read_bundled_catalog() if args.merge_bundled or args.bundle else ({}, {})
    existing = {}
    if args.merge:
        existing = object_or_empty(json.loads(args.merge.read_bytes()))
    elif args.merge_bundled:
        for provider, models in bundled.items():
            chats = [model for model in models if model.get("type", "chat") == "chat"]
            if chats:
                existing[provider] = chats

    catalog, skipped_providers, skipped_models = generate(object_or_empty(upstream), existing, args.strict)
    write_json(args.output, catalog)
    print(f"wrote {args.output} · {len(catalog)} providers · {sum(map(len, catalog.values()))} models")
    if skipped_providers:
        print("providers without models.dev chat data or a usable endpoint: " + ", ".join(skipped_providers))
    if skipped_models:
        print(f"skipped model entries (no tool support or no endpoint): {skipped_models}")
    if args.bundle:
        write_bundle(args.bundle, catalog, bundled, manifest)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as error:
        sys.exit(str(error))
