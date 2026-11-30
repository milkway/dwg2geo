use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tempfile::{TempDir, tempdir};

use super::{
    ConvertRequest, OutputFormat, append_suffix, check_output_collision, ensure_nonempty_output,
    ensure_parent_directory, remove_stale,
    tools::{self, ToolInfo},
    validate_input,
};
use crate::{
    dwg,
    report::{
        self, ConversionOptions, ConversionReport, ExternalSummary, ExternalToolDiagnostic,
        Generator, OutputInfo, Step,
    },
};

#[derive(Debug, Serialize)]
struct DoctorReport {
    healthy: bool,
    routes: DoctorRoutes,
    tools: Vec<ToolInfo>,
}

#[derive(Debug, Serialize)]
struct DoctorRoutes {
    local_coordinates: RouteCapability,
    reprojection: RouteCapability,
}

#[derive(Debug, Serialize)]
struct RouteCapability {
    available: bool,
    required_tools: Vec<&'static str>,
}

impl DoctorRoutes {
    fn from_tools(tools: &[ToolInfo]) -> Self {
        let available = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .is_some_and(ToolInfo::is_available)
        };
        let dwgread = available("dwgread");
        Self {
            local_coordinates: RouteCapability {
                available: dwgread,
                required_tools: vec!["dwgread"],
            },
            reprojection: RouteCapability {
                available: dwgread && available("ogr2ogr"),
                required_tools: vec!["dwgread", "ogr2ogr"],
            },
        }
    }

    fn healthy(&self) -> bool {
        self.local_coordinates.available && self.reprojection.available
    }
}

pub fn doctor(json: bool) -> Result<()> {
    let tools = tools::probe_external_tools();
    let routes = DoctorRoutes::from_tools(&tools);
    let healthy = routes.healthy();

    if json {
        let report = DoctorReport {
            healthy,
            routes,
            tools,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        if !report.healthy {
            bail!("required external tools are not usable; see the JSON tool list");
        }
        return Ok(());
    }

    for tool in &tools {
        println!("{}: {}", tool.name, tool.human_status());
    }
    println!(
        "local-coordinates route: {} (requires dwgread)",
        capability_status(routes.local_coordinates.available)
    );
    println!(
        "reprojection route: {} (requires dwgread + ogr2ogr)",
        capability_status(routes.reprojection.available)
    );

    if !healthy {
        let missing: Vec<&str> = tools
            .iter()
            .filter(|tool| tool.required && !tool.is_available())
            .map(|tool| tool.name.as_str())
            .collect();
        bail!(
            "the external backend requires {} to be installed and working",
            missing.join(", ")
        );
    }

    Ok(())
}

fn capability_status(available: bool) -> &'static str {
    if available {
        "available"
    } else {
        "unavailable"
    }
}

pub fn convert(request: &ConvertRequest<'_>) -> Result<()> {
    let started = Instant::now();

    // The CLI rejects the native-only block-mode, output-format, and unit
    // flags before reaching here.
    debug_assert!(!request.preserve_inserts);
    debug_assert_eq!(request.output_format, OutputFormat::GeoJson);
    debug_assert!(request.source_units.is_none());
    debug_assert!(!request.allow_suspect_extents);
    debug_assert!(request.control_points.is_empty());
    debug_assert!(request.validate_boundary.is_none());

    validate_input(request.input)?;
    super::check_input_not_clobbered(request)?;
    check_output_collision(request.output, request.force)?;
    ensure_parent_directory(request.output)?;

    let source = dwg::inspect(request.input)
        .with_context(|| format!("cannot inspect input {}", request.input.display()))?;

    let mut warnings = Vec::new();
    if source.autocad_generation.contains("unknown") {
        warnings.push(format!(
            "input signature {:?} is not a known DWG generation; the external tools may reject it",
            source.signature
        ));
    }
    if request.allow_local_coordinates {
        warnings.push(
            "output uses raw drawing coordinates; no geographic CRS was established".to_string(),
        );
    }

    let external_tools = tools::probe_external_tools();

    // The finished file is renamed into place only after the pipeline and the
    // non-empty check succeed, so a failed run never leaves a partial output
    // and --force never destroys the previous output before a replacement
    // exists.
    let partial = append_suffix(request.output, ".partial");
    remove_stale(&partial)?;

    let mut steps = Vec::new();
    let mut external_diagnostics = Vec::new();
    let run = if let Some(source_crs) = request.source_crs {
        convert_with_reprojection(
            request,
            source_crs,
            &partial,
            &mut steps,
            &mut external_diagnostics,
            &mut warnings,
        )
    } else if request.allow_local_coordinates {
        convert_local_coordinates(
            request,
            &partial,
            &mut steps,
            &mut external_diagnostics,
            &mut warnings,
        )
    } else {
        bail!(
            "internal validation error: neither a source CRS nor local-coordinate permission was provided"
        )
    };

    let run = run
        .and_then(|()| ensure_nonempty_output(&partial))
        .and_then(|()| ensure_well_formed_json(&partial))
        .and_then(|()| summarize_external_output(&partial));
    let external_summary = match run {
        Ok(summary) => summary,
        Err(error) => {
            let _ = fs::remove_file(&partial);
            return Err(error);
        }
    };

    fs::rename(&partial, request.output).with_context(|| {
        format!(
            "cannot move finished output into place at {}",
            request.output.display()
        )
    })?;

    let output_size = fs::metadata(request.output).map(|m| m.len()).unwrap_or(0);
    let conversion_report = ConversionReport {
        report_version: report::REPORT_VERSION,
        generator: Generator::current(),
        source,
        options: ConversionOptions {
            backend: "external",
            source_crs: request.source_crs.map(str::to_string),
            target_crs: request
                .source_crs
                .is_some()
                .then(|| request.target_crs.to_string()),
            allow_local_coordinates: request.allow_local_coordinates,
            force: request.force,
            keep_intermediate: request.keep_intermediate,
            include_layers: request.include_layers.to_vec(),
            exclude_layers: request.exclude_layers.to_vec(),
            polygonize_closed: request.polygonize_closed,
            // Always None here: the CLI rejects the native-only tessellation
            // and block-mode flags for the external backend.
            curve_tolerance: request.curve_tolerance,
            block_mode: None,
            output_format: None,
            source_units: None,
        },
        external_tools,
        steps,
        warnings,
        native: None,
        output: OutputInfo {
            path: request.output.display().to_string(),
            size_bytes: output_size,
        },
        total_duration_ms: started.elapsed().as_millis() as u64,
    };

    let report_file = report::report_path(request.output);
    report::write_external(
        &conversion_report,
        &external_diagnostics,
        &external_summary,
        &report_file,
    )?;

    eprintln!("wrote {}", request.output.display());
    eprintln!("wrote report {}", report_file.display());

    Ok(())
}

fn convert_with_reprojection(
    request: &ConvertRequest<'_>,
    source_crs: &str,
    partial: &Path,
    steps: &mut Vec<Step>,
    diagnostics: &mut Vec<ExternalToolDiagnostic>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let (dxf_path, temporary): (PathBuf, Option<TempDir>) = if request.keep_intermediate {
        (append_suffix(request.output, ".intermediate.dxf"), None)
    } else {
        let temporary = tempdir().context("cannot create temporary conversion directory")?;
        (temporary.path().join("intermediate.dxf"), Some(temporary))
    };

    let mut dwgread = Command::new("dwgread");
    dwgread
        .arg("-O")
        .arg("DXF")
        .arg("-o")
        .arg(positional(&dxf_path))
        .arg(positional(request.input));
    record_run(
        run_checked(
            dwgread,
            "LibreDWG conversion to DXF",
            temporary.as_ref().map(TempDir::path),
        )?,
        steps,
        diagnostics,
        warnings,
    );

    let mut ogr2ogr = Command::new("ogr2ogr");
    ogr2ogr
        .arg("-f")
        .arg("GeoJSON")
        .arg("-dim")
        .arg("XY")
        .arg("-s_srs")
        .arg(source_crs)
        .arg("-t_srs")
        .arg(request.target_crs);

    if let Some(clause) = layer_where_clause(request.include_layers, request.exclude_layers) {
        ogr2ogr.arg("-where").arg(clause);
    }

    ogr2ogr.arg(positional(partial)).arg(positional(&dxf_path));
    record_run(
        run_checked(
            ogr2ogr,
            "GDAL conversion and reprojection",
            temporary.as_ref().map(TempDir::path),
        )?,
        steps,
        diagnostics,
        warnings,
    );

    if request.keep_intermediate {
        eprintln!("kept intermediate DXF {}", dxf_path.display());
    }

    Ok(())
}

fn convert_local_coordinates(
    request: &ConvertRequest<'_>,
    partial: &Path,
    steps: &mut Vec<Step>,
    diagnostics: &mut Vec<ExternalToolDiagnostic>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    if request.keep_intermediate {
        warnings.push(
            "the local-coordinates route produces GeoJSON directly; there is no intermediate DXF to keep"
                .to_string(),
        );
    }

    let mut dwgread = Command::new("dwgread");
    dwgread
        .arg("-O")
        .arg("GeoJSON")
        .arg("-o")
        .arg(positional(partial))
        .arg(positional(request.input));

    record_run(
        run_checked(dwgread, "LibreDWG direct GeoJSON conversion", None)?,
        steps,
        diagnostics,
        warnings,
    );
    Ok(())
}

/// A path as a command-line argument the tool cannot mistake for an option:
/// dwgread and ogr2ogr read any argument starting with `-` as a flag, so a
/// relative path like `-plan.dwg` goes out as `./-plan.dwg`.
fn positional(path: &Path) -> PathBuf {
    if path.as_os_str().to_string_lossy().starts_with('-') {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Restrict the GDAL route to a layer subset via an attribute filter on the
/// DXF driver's `Layer` field.
fn layer_where_clause(include: &[String], exclude: &[String]) -> Option<String> {
    if !include.is_empty() {
        Some(format!("Layer IN ({})", quoted_list(include)))
    } else if !exclude.is_empty() {
        Some(format!("Layer NOT IN ({})", quoted_list(exclude)))
    } else {
        None
    }
}

fn quoted_list(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("'{}'", name.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// External tools can emit syntactically broken JSON — LibreDWG's GeoJSON
/// writer prints NaN coordinates as bare `-nan` tokens, for example. A
/// corrupt file must fail the conversion instead of being delivered.
fn ensure_well_formed_json(path: &Path) -> Result<()> {
    let file = fs::File::open(path)
        .with_context(|| format!("cannot reopen {} for validation", path.display()))?;
    let reader = std::io::BufReader::new(file);
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let parsed = serde::de::IgnoredAny::deserialize(&mut deserializer)
        .map_err(anyhow::Error::from)
        .and_then(|_| deserializer.end().map_err(anyhow::Error::from));
    if let Err(error) = parsed {
        bail!(
            "the conversion tool produced malformed JSON ({error}); the drawing may contain values JSON cannot represent, such as NaN coordinates. Try the GDAL route with --source-crs, which sanitizes geometry"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct ExternalFeatureCollection {
    #[serde(rename = "type")]
    kind: String,
    features: Vec<ExternalFeature>,
}

#[derive(Deserialize)]
struct ExternalFeature {
    #[serde(default)]
    geometry: Option<ExternalGeometry>,
}

#[derive(Deserialize)]
struct ExternalGeometry {
    #[serde(rename = "type")]
    kind: String,
    /// Checked while parsing, never stored.
    #[serde(default)]
    #[allow(dead_code)]
    coordinates: NumericCoordinates,
    #[serde(default)]
    geometries: Vec<ExternalGeometry>,
}

/// GeoJSON geometry types (RFC 7946 section 1.4).
const GEOMETRY_TYPES: &[&str] = &[
    "Point",
    "MultiPoint",
    "LineString",
    "MultiLineString",
    "Polygon",
    "MultiPolygon",
    "GeometryCollection",
];

impl ExternalGeometry {
    /// The first geometry type, here or nested in a collection, that GeoJSON
    /// does not define.
    fn unknown_type(&self) -> Option<&str> {
        if !GEOMETRY_TYPES.contains(&self.kind.as_str()) {
            return Some(&self.kind);
        }
        self.geometries
            .iter()
            .find_map(ExternalGeometry::unknown_type)
    }
}

/// A `coordinates` member that parses only as numbers nested in arrays. A
/// tool can exit successfully and still write `null` (or a string) where a
/// coordinate belongs; that is well-formed JSON and not a geometry.
#[derive(Default)]
struct NumericCoordinates;

impl<'de> Deserialize<'de> for NumericCoordinates {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = NumericCoordinates;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a coordinate number or nested arrays of coordinate numbers")
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                if value.is_finite() {
                    Ok(NumericCoordinates)
                } else {
                    Err(E::custom("non-finite coordinate"))
                }
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(NumericCoordinates)
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(NumericCoordinates)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                while sequence.next_element::<NumericCoordinates>()?.is_some() {}
                Ok(NumericCoordinates)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

fn summarize_external_output(path: &Path) -> Result<ExternalSummary> {
    let file = fs::File::open(path)
        .with_context(|| format!("cannot reopen {} for reconciliation", path.display()))?;
    let collection: ExternalFeatureCollection =
        serde_json::from_reader(std::io::BufReader::new(file))
            .with_context(|| format!("cannot parse {} for reconciliation", path.display()))?;
    if collection.kind != "FeatureCollection" {
        bail!("the conversion tool did not produce a GeoJSON FeatureCollection");
    }

    let mut geometry_type_counts = BTreeMap::new();
    for feature in &collection.features {
        if let Some(unknown) = feature
            .geometry
            .as_ref()
            .and_then(ExternalGeometry::unknown_type)
        {
            bail!("the conversion tool produced a geometry of unknown type {unknown:?}");
        }
        let geometry_type = feature
            .geometry
            .as_ref()
            .map_or("<null>", |geometry| geometry.kind.as_str());
        *geometry_type_counts
            .entry(geometry_type.to_string())
            .or_insert(0) += 1;
    }

    Ok(ExternalSummary {
        total_features: collection.features.len(),
        geometry_type_counts,
    })
}

struct CheckedRun {
    step: Step,
    stdout_excerpt: Option<String>,
    stderr_excerpt: Option<String>,
}

fn record_run(
    run: CheckedRun,
    steps: &mut Vec<Step>,
    diagnostics: &mut Vec<ExternalToolDiagnostic>,
    warnings: &mut Vec<String>,
) {
    let step_index = steps.len();
    if let Some(stderr) = &run.stderr_excerpt {
        warnings.push(format!(
            "external tool emitted stderr during {}: {stderr}",
            run.step.purpose
        ));
    }
    if run.stdout_excerpt.is_some() || run.stderr_excerpt.is_some() {
        diagnostics.push(ExternalToolDiagnostic {
            step_index,
            stdout_excerpt: run.stdout_excerpt,
            stderr_excerpt: run.stderr_excerpt,
        });
    }
    steps.push(run.step);
}

fn run_checked(
    mut command: Command,
    purpose: &str,
    temporary_directory: Option<&Path>,
) -> Result<CheckedRun> {
    let rendered = render_command(&command, temporary_directory);
    let program = command.get_program().to_string_lossy().into_owned();

    let started = Instant::now();
    let output = command.output().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow!(
                "{purpose} failed: `{program}` was not found in PATH; {}; run `dwg2geo doctor` to check the external tools",
                tools::install_hint(&program)
            )
        } else {
            anyhow!("failed to start {purpose} ({rendered}): {error}")
        }
    })?;
    let duration_ms = started.elapsed().as_millis() as u64;

    if output.status.success() {
        return Ok(CheckedRun {
            step: Step {
                purpose: purpose.to_string(),
                command: rendered,
                duration_ms,
            },
            stdout_excerpt: bounded_excerpt(&output.stdout, 2_000),
            stderr_excerpt: bounded_excerpt(&output.stderr, 2_000),
        });
    }

    let stderr = bounded_text(&output.stderr, 8_000);
    let stdout = bounded_text(&output.stdout, 2_000);

    bail!(
        "{purpose} failed\ncommand: {rendered}\nstatus: {}\nstderr: {}\nstdout: {}",
        output.status,
        stderr,
        stdout
    )
}

fn render_command(command: &Command, temporary_directory: Option<&Path>) -> String {
    let rendered = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(render_arg)
        .collect::<Vec<_>>()
        .join(" ");
    match temporary_directory {
        Some(directory) => rendered.replace(directory.to_string_lossy().as_ref(), "<tmp>"),
        None => rendered,
    }
}

fn render_arg(value: &OsStr) -> String {
    let text = value.to_string_lossy();
    if text.contains(char::is_whitespace) {
        format!("{:?}", text)
    } else {
        text.into_owned()
    }
}

fn bounded_text(bytes: &[u8], max_bytes: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "(empty)".to_string();
    }
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }

    let mut boundary = max_bytes;
    while !trimmed.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!("{}… [truncated]", trimmed[..boundary].trim())
}

fn bounded_excerpt(bytes: &[u8], max_bytes: usize) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(bounded_text(bytes, max_bytes))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::{bounded_text, layer_where_clause, positional, render_arg};

    #[test]
    fn dash_leading_paths_cannot_be_read_as_options() {
        use std::path::Path;
        assert_eq!(positional(Path::new("-plan.dwg")), Path::new("./-plan.dwg"));
        assert_eq!(positional(Path::new("plan.dwg")), Path::new("plan.dwg"));
        assert_eq!(
            positional(Path::new("/tmp/-plan.dwg")),
            Path::new("/tmp/-plan.dwg")
        );
    }

    #[test]
    fn quotes_arguments_with_spaces() {
        assert_eq!(
            render_arg(OsStr::new("Corredor Sul.dwg")),
            "\"Corredor Sul.dwg\""
        );
    }

    #[test]
    fn truncates_long_subprocess_output() {
        let value = bounded_text(b"abcdefghij", 5);
        assert!(value.starts_with("abcde"));
        assert!(value.contains("truncated"));
    }

    #[test]
    fn reports_empty_subprocess_output_explicitly() {
        assert_eq!(bounded_text(b"  \n ", 100), "(empty)");
    }

    #[test]
    fn builds_include_clause_and_escapes_quotes() {
        let clause = layer_where_clause(&["EIXO".to_string(), "d'água".to_string()], &[]);
        assert_eq!(clause.as_deref(), Some("Layer IN ('EIXO', 'd''água')"));
    }

    #[test]
    fn builds_exclude_clause() {
        let clause = layer_where_clause(&[], &["MOLDURA".to_string()]);
        assert_eq!(clause.as_deref(), Some("Layer NOT IN ('MOLDURA')"));
    }

    #[test]
    fn no_layer_filter_means_no_clause() {
        assert_eq!(layer_where_clause(&[], &[]), None);
    }

    #[test]
    fn rejects_malformed_json_output() {
        let mut file = tempfile::NamedTempFile::new().expect("temporary file");
        std::io::Write::write_all(
            &mut file,
            br#"{"type":"FeatureCollection","features":[[ -nan, -nan ]]}"#,
        )
        .expect("write fixture");

        let error = super::ensure_well_formed_json(file.path()).expect_err("nan output must fail");
        assert!(error.to_string().contains("malformed JSON"));
    }

    fn summarize(json: &str) -> anyhow::Result<crate::report::ExternalSummary> {
        let mut file = tempfile::NamedTempFile::new().expect("temporary file");
        std::io::Write::write_all(&mut file, json.as_bytes()).expect("write fixture");
        super::summarize_external_output(file.path())
    }

    #[test]
    fn rejects_geometries_that_are_json_but_not_geojson() {
        for geometry in [
            r#"{"type":"Point","coordinates":[null,0]}"#,
            r#"{"type":"Point","coordinates":null}"#,
            r#"{"type":"LineString","coordinates":[[0,0],["1",1]]}"#,
            r#"{"type":"Blob","coordinates":[0,0]}"#,
            r#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[0,null]}]}"#,
        ] {
            let json = format!(
                r#"{{"type":"FeatureCollection","features":[{{"type":"Feature","geometry":{geometry}}}]}}"#
            );
            assert!(summarize(&json).is_err(), "accepted {geometry}");
        }
    }

    #[test]
    fn accepts_valid_and_null_geometries() {
        let summary = summarize(
            r#"{"type":"FeatureCollection","features":[
                {"type":"Feature","geometry":{"type":"Point","coordinates":[1,2.5]}},
                {"type":"Feature","geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]]]}},
                {"type":"Feature","geometry":{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[0,0,3]}]}},
                {"type":"Feature","geometry":null}
            ]}"#,
        )
        .expect("valid collection");
        assert_eq!(summary.total_features, 4);
    }

    #[test]
    fn accepts_well_formed_json_output() {
        let mut file = tempfile::NamedTempFile::new().expect("temporary file");
        std::io::Write::write_all(&mut file, br#"{"type":"FeatureCollection","features":[]}"#)
            .expect("write fixture");

        super::ensure_well_formed_json(file.path()).expect("valid output must pass");
    }
}
