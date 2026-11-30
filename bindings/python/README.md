# dwg2geo (Python)

Convert engineering **DWG drawings to GeoJSON** from Python — the pure-Rust [dwg2geo](https://github.com/milkway/dwg2geo) converter as a native extension. No AutoCAD, no LibreDWG, no GDAL needed.

DWG parsing is done by [acadrust](https://github.com/hakanaktt/acadrust), a third-party Rust library by Hakan AK (MPL-2.0), which this package contains in compiled form; dwg2geo adds the GeoJSON conversion, diagnostics and reports on top. Not affiliated with Autodesk; DWG and AutoCAD are trademarks of Autodesk, Inc.

```bash
pip install dwg2geo
```

```python
import json
import dwg2geo

result = dwg2geo.convert_file("drawing.dwg")           # or dwg2geo.convert(raw_bytes)
fc = json.loads(result["geojson"])                     # GeoJSON FeatureCollection (local drawing coords)

print(result["feature_count"], "features")
print(result["converted"])                             # per-entity-type counts
print(result["skipped"], result["failed"])             # with reasons — auditable
```

Options: `convert(data, polygonize_closed=False, curve_tolerance=None)`.

The result dict mirrors dwg2geo's `EmbedResult`:

| key | meaning |
|---|---|
| `geojson` | `FeatureCollection` string in the drawing's local coordinates |
| `feature_count`, `model_space_entities` | totals |
| `converted` / `skipped` / `failed` | per-entity-type outcomes with reasons |
| `warnings` | conversion warnings |
| `bbox` | `[minx, miny, maxx, maxy]` or `None` |
| `source_sha256` | hash of the input bytes (audit trail) |
| `geodata` | the drawing's GEODATA (geographic location) object summary, or `None` — coordinate type, design/reference points, units, and the first 240 chars of its coordinate-system definition (WKT or MapGuide XML) |
| `crs_text_hints` | text strings from **any** space (model, paper-space layouts, block definitions, INSERT attribute values) that mention a CRS keyword (`UTM`, `SIRGAS`, `SAD69`, `WGS`, `FUSO`, `ZONE`, `DATUM`, `EPSG`, …), each as `{text, space, entity_type, handle}`, capped at 32 |

`curve_tolerance` must be a positive number of drawing units; anything else raises `ValueError`.

Features carry resolved CAD style metadata (`layer`, `color_rgb`, `color_index`, `linetype`, `lineweight_mm`, text properties…). Coordinates are **local** — georeference with e.g. [pyproj](https://pyproj4.github.io/pyproj/) using the drawing's known CRS; dwg2geo never guesses one:

```python
from pyproj import Transformer
transformer = Transformer.from_crs("EPSG:31983", "EPSG:4326", always_xy=True)
lon, lat = transformer.transform(x, y)
```

Deterministic: the same bytes always produce byte-identical GeoJSON on a given platform (across platforms — native vs WebAssembly — a few floating-point values may differ in the last digit).

License: MIT (dwg2geo). The wheel also contains third-party Rust crates in compiled form, each under its own license — among them [acadrust](https://github.com/hakanaktt/acadrust) (© Hakan AK, [MPL-2.0](https://www.mozilla.org/MPL/2.0/), used unmodified; source at [crates.io](https://crates.io/crates/acadrust) and in its repository). Texts of all dependency licenses: [THIRD-PARTY-LICENSES.md](https://github.com/milkway/dwg2geo/blob/main/THIRD-PARTY-LICENSES.md).
