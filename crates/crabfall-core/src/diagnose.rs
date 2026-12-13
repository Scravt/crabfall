//! Motor de hallazgos deterministas (rebanada 5).
//!
//! Cada regla lee lo medido (series por segundo, métricas por paso, totales) y, si
//! detecta un patrón, devuelve un hallazgo con su evidencia. No interpreta el código:
//! eso lo hace el agente a partir de `source`, y lo marca como hipótesis.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    engine::http::FailureKind,
    load::LoadPlan,
    metrics::{Point, RunResult, StepPoint, StepResult},
    scenario::Source,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    High,
    Medium,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    pub from_s: u32,
    pub to_s: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub severity: Severity,
    /// Una línea, con los números que importan.
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<Window>,
    /// Métricas que sostienen el hallazgo.
    pub evidence: Value,
    /// Causas probables a investigar, de más a menos probable. No son conclusiones.
    pub causes: Vec<String>,
}

/// Umbrales de las reglas. Están juntos para poder ajustarlos con el laboratorio.
/// Lo que se suma a "3× la base" (quiebre, ancho de banda) y la distancia mínima entre p50 y
/// p99 de la cola larga. Se puede cambiar con `latency_margin` (ADR-018 §3).
const DEFAULT_LATENCY_MARGIN_MS: f64 = 50.0;
const MAX_LAG_P99_MS: f64 = 5.0;
const DEGRADED_FACTOR: f64 = 3.0;
const ERROR_RATE_HIGH: f64 = 0.05;
const ERROR_RATE_LOW: f64 = 0.01;
const DROPPED_MAX_RATIO: f64 = 0.01;
const DRIFT_FACTOR: f64 = 2.0;
const DRIFT_MIN_DELTA_MS: f64 = 20.0;
const DRIFT_MIN_R2: f64 = 0.6;
const TAIL_RATIO: f64 = 10.0;
const TAIL_MIN_REQUESTS: u64 = 200;
const NEW_CONN_RATIO: f64 = 0.10;
const NEW_CONN_MIN_REQUESTS: u64 = 100;
/// Por debajo de 1 MB/s no se busca un techo de ancho de banda.
const BANDWIDTH_MIN_BYTES_PER_S: f64 = 1024.0 * 1024.0;
/// Un segundo está "en el techo" si mueve al menos esta fracción del pico.
const BANDWIDTH_PLATEAU: f64 = 0.85;
const BANDWIDTH_MIN_SECONDS: usize = 5;
/// Desde que se llega al techo, al menos esta fracción de los segundos se queda ahí.
const BANDWIDTH_MIN_SHARE: f64 = 0.7;
/// La carga pide al menos esto por encima de lo que se mueve.
const BANDWIDTH_DEMAND_FACTOR: f64 = 1.25;
/// `time_split` (ADR-018): solo pasos con suficientes respuestas y que no sean rápidos.
const SPLIT_MIN_RESPONSES: u64 = 100;
const SPLIT_MIN_P50_MS: f64 = 50.0;
/// La parte que domina se lleva al menos esta fracción del p50 de la latencia.
const SPLIT_DOMINANT: f64 = 0.6;
/// Desde acá, el TTFB incluye mandar un body que pesa (una subida).
const SPLIT_UPLOAD_BYTES: f64 = 64.0 * 1024.0;
/// `fixed_concurrency`: con VUs fijos, un paso así de lento merece repetir con una rampa.
const FIXED_SLOW_P50_MS: f64 = 100.0;
/// `vus_exhausted` (ADR-020): por debajo de esta parte de su tiempo esperando al servidor, los
/// VUs están ocupados en pausas, no en el servidor.
const POOL_BUSY_MAX: f64 = 0.5;
/// Margen sobre los VUs que pide la ley de Little, para las variaciones de cada iteración.
const POOL_HEADROOM: f64 = 1.2;

/// Las reglas que se pueden apagar, por el id de su hallazgo. `invalid_result` no: dice si los
/// números valen.
pub const RULES: &[&str] = &[
    "breaking_point",
    "capacity_exceeded",
    "degradation_over_time",
    "error_threshold",
    "long_tail",
    "new_connections",
    "bandwidth_limit",
    "time_split",
    "fixed_concurrency",
    "vus_exhausted",
];

/// Lo que la persona ajusta del diagnóstico (ADR-018 §3): reglas apagadas y dos márgenes con
/// nombre. Sin ajustes valen las constantes de arriba. No cambia el tráfico: no se firma.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Reglas apagadas, por el id de su hallazgo.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<String>,
    /// En lugar de los 50 ms del quiebre, el ancho de banda y la cola larga.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_margin_ms: Option<f64>,
    /// En lugar de las requests mínimas de `long_tail` (200), `new_connections` y `time_split` (100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_requests: Option<u64>,
}

impl Settings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Una línea: `off long_tail · latency margin 100 ms · min requests 50`; vacía sin ajustes.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.off.is_empty() {
            parts.push(crate::tr!("off {}", "apagadas {}", self.off.join(", ")));
        }
        if let Some(m) = self.latency_margin_ms {
            parts.push(crate::tr!(
                "latency margin {m} ms",
                "margen de latencia {m} ms"
            ));
        }
        if let Some(n) = self.min_requests {
            parts.push(crate::tr!("min requests {n}", "requests mínimas {n}"));
        }
        parts.join(" · ")
    }

    fn margin(&self) -> f64 {
        self.latency_margin_ms.unwrap_or(DEFAULT_LATENCY_MARGIN_MS)
    }

    fn min_requests(&self, default: u64) -> u64 {
        self.min_requests.unwrap_or(default)
    }
}

pub fn diagnose(load: &LoadPlan, r: &RunResult, settings: &Settings) -> Vec<Finding> {
    if r.aborted.is_some() {
        return vec![];
    }
    // Solo las ventanas de la carga, sin la cola de `graceful_stop`.
    let windows = (load.duration().as_secs_f64().ceil() as usize).min(r.series.points.len());
    let points = &r.series.points[..windows];
    let ramping = matches!(load, LoadPlan::Open { ramping: true, .. });

    let mut out = Vec::new();
    out.extend(invalid_result(r));
    let mut saturated = false;
    // Si faltaron VUs y no por el servidor, el quiebre y la capacidad hablarían de él sin razón.
    let pool = match load {
        // Los VUs que no completaron `vu_setup` no cargan: cuentan los que quedaron.
        LoadPlan::Open { max_vus, .. } => {
            let lost = r.vu_setup.as_ref().map_or(0, |v| v.failed);
            vus_exhausted(r, points, max_vus.saturating_sub(lost), lost)
        }
        LoadPlan::Closed { .. } => None,
    };
    let pool_limited = pool.is_some();
    out.extend(pool);
    if ramping {
        if !pool_limited && let Some(f) = breaking_point(r, points, settings.margin()) {
            saturated = true;
            out.push(f);
        }
    } else {
        if !pool_limited && let Some(f) = capacity_exceeded(r, points) {
            saturated = true;
            out.push(f);
        }
        out.extend(degradation_over_time(r, points));
    }
    let rtt = round_trip(r);
    out.extend(bandwidth_limit(points, settings.margin()));
    for (step, series) in r.steps.iter().zip(&r.series.steps) {
        out.extend(error_threshold(
            step,
            &series.points[..windows.min(series.points.len())],
            points,
            Session::of(r),
        ));
        if !saturated {
            out.extend(long_tail(step, settings));
        }
        out.extend(new_connections(step, load.concurrency(), settings));
        out.extend(time_split(step, rtt, saturated, settings));
    }
    if let LoadPlan::Closed { vus, .. } = load
        && !saturated
    {
        out.extend(fixed_concurrency(r, *vus));
    }
    // Las apagadas se calculan igual (la saturación decide otras reglas) pero no se muestran.
    out.retain(|f| !settings.off.contains(&f.id));
    out.sort_by_key(|f| f.severity);
    out
}

fn invalid_result(r: &RunResult) -> Option<Finding> {
    let lag = r.scheduler_lag_ms?;
    (lag.p99 > MAX_LAG_P99_MS).then(|| Finding {
        id: "invalid_result".into(),
        severity: Severity::High,
        title: crate::tr!("Unreliable result: the generator was late (lag p99 {} ms). Do not draw conclusions from this run.", "Resultado no confiable: el generador llegó tarde (lag p99 {} ms). No saques conclusiones de esta corrida.",
            lag.p99
        ),
        step: None,
        source: None,
        window: None,
        evidence: json!({ "scheduler_lag_ms": { "p50": lag.p50, "p99": lag.p99, "max": lag.max } }),
        causes: vec![
            crate::tr!("The machine generating the load is saturated (CPU) or shared with the server.", "La máquina que genera la carga está saturada (CPU) o compartida con el servidor."),
            crate::tr!("Repeat with less load, or generate from another machine.", "Repetir con menos carga, o generar desde otra máquina."),
        ],
    })
}

/// El tráfico (bytes enviados + recibidos por segundo) llega a un techo y se queda ahí,
/// mientras la carga pide bastante más y la latencia sube: el límite puede ser el ancho de
/// banda (ADR-013) y no el servidor. Lo que pedía la carga se estima con los bytes por
/// iteración de antes del techo.
fn bandwidth_limit(points: &[Point], margin: f64) -> Option<Finding> {
    let bytes = |p: &Point| (p.bytes_sent + p.bytes_received) as f64;
    let peak = points.iter().map(bytes).fold(0.0, f64::max);
    if peak < BANDWIDTH_MIN_BYTES_PER_S {
        return None;
    }
    let ceiling = BANDWIDTH_PLATEAU * peak;
    let t0 = points.iter().position(|p| bytes(p) >= ceiling)?;
    let (before, window) = points.split_at(t0);
    let at_ceiling = window.iter().filter(|p| bytes(p) >= ceiling).count();
    if at_ceiling < BANDWIDTH_MIN_SECONDS
        || (at_ceiling as f64) < BANDWIDTH_MIN_SHARE * window.len() as f64
    {
        return None;
    }
    let (before_bytes, before_started) = before
        .iter()
        .fold((0.0, 0), |(b, s), p| (b + bytes(p), s + p.started));
    if before_started == 0 {
        return None;
    }
    let per_iteration = before_bytes / before_started as f64;
    let n = window.len() as f64;
    let moved = window.iter().map(bytes).sum::<f64>() / n;
    let demanded = window.iter().map(offered).sum::<u64>() as f64 / n * per_iteration;
    if demanded < BANDWIDTH_DEMAND_FACTOR * moved {
        return None;
    }
    let base = baseline(before, |p| p.p95)?;
    let after = median(window.iter().filter_map(|p| p.p95).collect())?;
    if after < (base * DEGRADED_FACTOR).max(base + margin) {
        return None;
    }
    let size = |b: f64| format!("{}/s", crate::upload::size(b as usize));
    let mbit = |b: f64| b * 8.0 / 1_000_000.0;
    let from = window[0].t;
    Some(Finding {
        id: "bandwidth_limit".into(),
        severity: Severity::Medium,
        title: crate::tr!(
            "Traffic levels off at ~{} ({:.0} Mbit/s) from second {from} while the load asks for ~{}: the limit may be the bandwidth, not the server",
            "El tráfico se estanca en ~{} ({:.0} Mbit/s) desde el segundo {from} mientras la carga pide ~{}: el límite puede ser el ancho de banda, no el servidor",
            size(moved),
            mbit(moved),
            size(demanded)
        ),
        step: None,
        source: None,
        window: Some(Window {
            from_s: from,
            to_s: points.last().map_or(from, |p| p.t),
        }),
        evidence: json!({
            "peak_bytes_per_s": peak.round(),
            "peak_mbit_per_s": (mbit(peak) * 10.0).round() / 10.0,
            "moved_bytes_per_s": moved.round(),
            "demanded_bytes_per_s": demanded.round(),
            "bytes_per_iteration": per_iteration.round(),
            "baseline_p95_ms": base,
            "p95_ms": after,
        }),
        causes: vec![
            crate::tr!(
                "The link between the generator and the server is full: Wi-Fi, VPN, the network card or the provider's plan. Measure it (iperf) or run the generator next to the server.",
                "El enlace entre el generador y el servidor está lleno: Wi-Fi, VPN, la placa de red o el plan del proveedor. Medilo (iperf) o corré el generador al lado del servidor."
            ),
            crate::tr!(
                "A proxy, CDN or the server itself limits bandwidth per connection or per client.",
                "Un proxy, una CDN o el propio servidor limita el ancho de banda por conexión o por cliente."
            ),
            crate::tr!(
                "The responses (or uploads) are large: compress them (gzip, br), paginate, or send less.",
                "Las respuestas (o los uploads) son grandes: comprimilas (gzip, br), paginá o mandá menos."
            ),
        ],
    })
}

/// Iteraciones planificadas en la ventana: iniciadas + descartadas.
fn offered(p: &Point) -> u64 {
    p.started + p.dropped
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    Some(values[values.len() / 2])
}

/// p95 típico de las primeras ventanas con datos: la referencia "sana".
fn baseline<T>(points: &[T], p95: impl Fn(&T) -> Option<f64>) -> Option<f64> {
    let with_data: Vec<f64> = points.iter().filter_map(&p95).collect();
    let n = (with_data.len() / 10).max(3).min(with_data.len());
    median(with_data[..n].to_vec())
}

fn degraded(p: &Point, base: f64, margin: f64) -> bool {
    let error_rate = if p.requests > 0 {
        p.errors as f64 / p.requests as f64
    } else {
        0.0
    };
    let slow = p
        .p95
        .is_some_and(|v| v > (base * DEGRADED_FACTOR).max(base + margin));
    p.dropped > 0 || slow || error_rate >= ERROR_RATE_HIGH
}

/// Primera ventana degradada que se sostiene (2 de 3 desde ella).
fn first_sustained(flags: &[bool]) -> Option<usize> {
    (0..flags.len()).find(|&i| {
        let next = &flags[i..(i + 3).min(flags.len())];
        flags[i] && next.iter().filter(|f| **f).count() >= next.len().min(2)
    })
}

/// El paso que más empeoró desde su base en las ventanas `from..`.
fn culprit(r: &RunResult, from: usize) -> Option<(&StepResult, f64, f64, f64)> {
    r.steps
        .iter()
        .zip(&r.series.steps)
        .filter_map(|(step, series)| {
            let base = baseline(
                &series.points[..from.min(series.points.len()).max(1)],
                |p: &StepPoint| p.p95,
            )?;
            let after = median(
                series
                    .points
                    .iter()
                    .skip(from)
                    .take(3)
                    .filter_map(|p| p.p95)
                    .collect(),
            )?;
            Some((step, base, after, after / base.max(0.001)))
        })
        .max_by(|a, b| a.3.total_cmp(&b.3))
}

/// Pasos cuyo p95 al menos se duplicó desde `from`: si son varios, el recurso es compartido.
fn affected_steps(r: &RunResult, from: usize) -> Vec<String> {
    r.steps
        .iter()
        .zip(&r.series.steps)
        .filter(|(_, series)| {
            let base = baseline(
                &series.points[..from.min(series.points.len()).max(1)],
                |p: &StepPoint| p.p95,
            );
            let after = median(
                series
                    .points
                    .iter()
                    .skip(from)
                    .take(3)
                    .filter_map(|p| p.p95)
                    .collect(),
            );
            matches!((base, after), (Some(b), Some(a)) if a >= 2.0 * b && a - b >= 10.0)
        })
        .map(|(step, _)| step.name.clone())
        .collect()
}

fn saturation_causes(affected: &[String]) -> Vec<String> {
    let mut causes = Vec::new();
    if affected.len() >= 2 {
        causes.push(crate::tr!("Several steps degrade together ({}): a shared resource (CPU, event loop, database connection pool, thread pool).", "Varios pasos se degradan juntos ({}): recurso compartido (CPU, event loop, pool de conexiones a la base, thread pool).",
            affected.join(", ")
        ));
    } else {
        causes.push(crate::tr!("A resource of this endpoint runs out: connection pool, lock, external service with limited concurrency.", "Un recurso propio de este endpoint se agota: pool de conexiones, lock, servicio externo con concurrencia limitada."));
    }
    causes.push(crate::tr!(
        "Synchronous CPU work (hashing, serialization, regex) that blocks while serving.",
        "Trabajo de CPU sincrónico (hashing, serialización, regex) que bloquea mientras atiende."
    ));
    causes.push(crate::tr!(
        "An internal queue that grows when arrivals exceed capacity.",
        "Una cola interna que crece cuando la llegada supera la capacidad."
    ));
    causes
}

fn breaking_point(r: &RunResult, points: &[Point], margin: f64) -> Option<Finding> {
    let base = baseline(points, |p: &Point| p.p95)?;
    let flags: Vec<bool> = points.iter().map(|p| degraded(p, base, margin)).collect();
    let t = first_sustained(&flags)?;
    let at = &points[t];
    let after = &points[t..];
    let p95_after = median(after.iter().take(3).filter_map(|p| p.p95).collect());
    let dropped_after: u64 = after.iter().map(|p| p.dropped).sum();
    let max_throughput = points.iter().map(|p| p.requests).max().unwrap_or(0);
    let affected = affected_steps(r, t);
    let culprit = culprit(r, t);

    let mut title = crate::tr!(
        "Breaking point at ~{} it/s ({} req/s): p95 goes from {base} ms to {} ms",
        "Punto de quiebre en ~{} it/s ({} req/s): el p95 pasa de {base} ms a {} ms",
        offered(at),
        at.requests,
        p95_after.map_or("?".into(), |v| v.to_string())
    );
    if dropped_after > 0 {
        title.push_str(&crate::tr!(
            " and {dropped_after} iterations are dropped",
            " y se descartan {dropped_after} iteraciones"
        ));
    }
    if let Some((step, ..)) = culprit {
        title.push_str(&crate::tr!(
            "; the one that worsens most is `{}`",
            "; el que más empeora es `{}`",
            step.name
        ));
    }
    Some(Finding {
        id: "breaking_point".into(),
        severity: Severity::High,
        title,
        step: culprit.map(|(s, ..)| s.name.clone()),
        source: culprit.and_then(|(s, ..)| s.source.clone()),
        window: Some(Window {
            from_s: at.t,
            to_s: points.last().map_or(at.t, |p| p.t),
        }),
        evidence: json!({
            "offered_iterations_per_s": offered(at),
            "requests_per_s_at_break": at.requests,
            "max_requests_per_s": max_throughput,
            "baseline_p95_ms": base,
            "p95_ms_after_break": p95_after,
            "dropped_after_break": dropped_after,
            "steps_degraded": affected,
            "culprit": culprit.map(|(s, b, a, ratio)| json!({ "step": s.name, "baseline_p95_ms": b, "p95_ms": a, "ratio": (ratio * 10.0).round() / 10.0 })),
        }),
        causes: saturation_causes(&affected),
    })
}

/// Iteraciones descartadas con VUs que casi no esperan al servidor (ADR-020). Con pausas largas,
/// cada iteración retiene su VU mientras duerme: faltan VUs sin que el servidor se queje, y ni
/// la latencia ni los errores lo muestran. Cuando el servidor es el límite, los VUs pasan casi
/// todo su tiempo esperándolo.
fn vus_exhausted(r: &RunResult, points: &[Point], max_vus: u32, lost: u32) -> Option<Finding> {
    let planned = r.totals.planned.max(1);
    let ratio = r.totals.dropped as f64 / planned as f64;
    if ratio <= DROPPED_MAX_RATIO || r.totals.started == 0 || max_vus == 0 {
        return None;
    }
    let first = points.iter().position(|p| p.dropped > 0)?;
    let window = &points[first..];
    let sustained = median(window.iter().map(|p| p.started as f64).collect())?;
    if sustained <= 0.0 {
        return None;
    }
    // Con todos los VUs ocupados, sostienen VUs ÷ duración de la iteración (ley de Little).
    let iteration_s = f64::from(max_vus) / sustained;
    let waiting_s = r
        .steps
        .iter()
        .filter_map(|s| s.latency_ms.map(|l| l.mean * s.requests as f64))
        .sum::<f64>()
        / 1000.0
        / r.totals.started as f64;
    let busy = waiting_s / iteration_s;
    if busy >= POOL_BUSY_MAX {
        return None;
    }
    let peak = window.iter().map(offered).max().unwrap_or(0);
    let needed = (peak as f64 * iteration_s * POOL_HEADROOM).ceil() as u64;
    let mut causes = vec![
        crate::tr!(
            "Raise `max_vus` to ~{needed} for {peak} it/s (`--max-vus {needed}`), or shorten `think`.",
            "Subí `max_vus` a ~{needed} para {peak} it/s (`--max-vus {needed}`), o acortá el `think`."
        ),
        crate::tr!(
            "In an open model each iteration holds a VU for its whole duration, pauses included: VUs needed ≈ rate × iteration duration (Little's law).",
            "En el modelo abierto cada iteración retiene un VU toda su duración, pausas incluidas: VUs necesarios ≈ tasa × duración de la iteración (ley de Little)."
        ),
    ];
    if lost > 0 {
        causes.insert(
            0,
            crate::tr!(
                "{lost} VUs didn't complete `vu_setup` and never loaded: more `max_vus` doesn't help until they can log in (see `vu_setup` in the results; a login rate limit per IP, for instance).",
                "{lost} VUs no completaron `vu_setup` y nunca cargaron: más `max_vus` no sirve hasta que puedan entrar (ver `vu_setup` en los resultados; un rate limit del login por IP, por ejemplo)."
            ),
        );
    }
    Some(Finding {
        id: "vus_exhausted".into(),
        severity: Severity::Medium,
        title: crate::tr!(
            "{} iterations ({:.1}%) were dropped because the {max_vus} VUs were busy, but only {:.0}% of their time went to waiting for the server: each iteration takes ~{iteration_s:.1} s with its pauses, so the limit is `max_vus`, not the server",
            "Se descartaron {} iteraciones ({:.1}%) porque los {max_vus} VUs estaban ocupados, pero solo el {:.0}% de su tiempo fue esperar al servidor: cada iteración dura ~{iteration_s:.1} s con sus pausas, así que el límite es `max_vus`, no el servidor",
            r.totals.dropped,
            ratio * 100.0,
            busy * 100.0
        ),
        step: None,
        source: None,
        window: Some(Window {
            from_s: window[0].t,
            to_s: points.last().map_or(window[0].t, |p| p.t),
        }),
        evidence: json!({
            "max_vus": max_vus,
            "dropped": r.totals.dropped,
            "dropped_ratio": (ratio * 1000.0).round() / 1000.0,
            "sustained_iterations_per_s": sustained,
            "iteration_s": (iteration_s * 100.0).round() / 100.0,
            "waiting_s_per_iteration": (waiting_s * 1000.0).round() / 1000.0,
            "busy_share": (busy * 1000.0).round() / 1000.0,
            "peak_iterations_per_s": peak,
            "vus_needed": needed,
            "vus_lost_in_setup": lost,
        }),
        causes,
    })
}

fn capacity_exceeded(r: &RunResult, points: &[Point]) -> Option<Finding> {
    let planned = r.totals.planned.max(1);
    let ratio = r.totals.dropped as f64 / planned as f64;
    if ratio <= DROPPED_MAX_RATIO {
        return None;
    }
    let first = points.iter().position(|p| p.dropped > 0).unwrap_or(0);
    let saturated: Vec<&Point> = points.iter().skip(first).collect();
    let offered_rate = median(saturated.iter().map(|p| offered(p) as f64).collect()).unwrap_or(0.0);
    let sustained = median(saturated.iter().map(|p| p.started as f64).collect()).unwrap_or(0.0);
    let affected = affected_steps(r, first);
    let culprit = culprit(r, first).or_else(|| {
        r.steps
            .iter()
            .filter_map(|s| s.latency_ms.map(|l| (s, l.p95, l.p95, 1.0)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
    });
    Some(Finding {
        id: "capacity_exceeded".into(),
        severity: Severity::High,
        title: crate::tr!(
            "The requested rate ({offered_rate:.0} it/s) exceeds capacity: ~{sustained:.0} it/s were sustained and {:.1}% of the iterations were dropped",
            "La tasa pedida ({offered_rate:.0} it/s) supera la capacidad: se sostuvieron ~{sustained:.0} it/s y se descartó el {:.1}% de las iteraciones",
            ratio * 100.0
        ),
        step: culprit.map(|(s, ..)| s.name.clone()),
        source: culprit.and_then(|(s, ..)| s.source.clone()),
        window: Some(Window {
            from_s: points.get(first).map_or(0, |p| p.t),
            to_s: points.last().map_or(0, |p| p.t),
        }),
        evidence: json!({
            "offered_iterations_per_s": offered_rate,
            "sustained_iterations_per_s": sustained,
            "dropped": r.totals.dropped,
            "dropped_ratio": (ratio * 1000.0).round() / 1000.0,
            "steps_degraded": affected,
        }),
        causes: saturation_causes(&affected),
    })
}

/// Recta de mínimos cuadrados: (valor ajustado al inicio, al final, R²).
fn trend(values: &[(f64, f64)]) -> Option<(f64, f64, f64)> {
    if values.len() < 4 {
        return None;
    }
    let n = values.len() as f64;
    let (sx, sy) = values
        .iter()
        .fold((0.0, 0.0), |(a, b), (x, y)| (a + x, b + y));
    let (mx, my) = (sx / n, sy / n);
    let sxx: f64 = values.iter().map(|(x, _)| (x - mx).powi(2)).sum();
    let sxy: f64 = values.iter().map(|(x, y)| (x - mx) * (y - my)).sum();
    let syy: f64 = values.iter().map(|(_, y)| (y - my).powi(2)).sum();
    if sxx == 0.0 || syy == 0.0 {
        return None;
    }
    let slope = sxy / sxx;
    let r2 = sxy * sxy / (sxx * syy);
    let (first, last) = (values[0].0, values[values.len() - 1].0);
    Some((my + slope * (first - mx), my + slope * (last - mx), r2))
}

/// p95 por ventana como puntos (t, ms), salteando la primera si hay suficientes
/// (conexiones nuevas, calentamiento).
fn p95_points<T>(
    points: &[T],
    t: impl Fn(&T) -> u32,
    p95: impl Fn(&T) -> Option<f64>,
) -> Vec<(f64, f64)> {
    let skip = usize::from(points.len() >= 6);
    points
        .iter()
        .skip(skip)
        .filter_map(|p| Some((t(p) as f64, p95(p)?)))
        .collect()
}

fn degradation_over_time(r: &RunResult, points: &[Point]) -> Option<Finding> {
    // Con descartes, la latencia ya está explicada por la saturación.
    if points.len() < 5 || r.totals.dropped as f64 > r.totals.planned as f64 * DROPPED_MAX_RATIO {
        return None;
    }
    let (start, end, r2) = trend(&p95_points(points, |p| p.t, |p| p.p95))?;
    if r2 < DRIFT_MIN_R2
        || end < start.max(0.001) * DRIFT_FACTOR
        || end - start < DRIFT_MIN_DELTA_MS
    {
        return None;
    }
    let culprit = r
        .steps
        .iter()
        .zip(&r.series.steps)
        .filter_map(|(s, series)| {
            let pts = &series.points[..points.len().min(series.points.len())];
            let (a, b, _) = trend(&p95_points(pts, |p| p.t, |p| p.p95))?;
            Some((s, b - a))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(s, _)| s);
    let round1 = |x: f64| (x * 10.0).round() / 10.0;
    Some(Finding {
        id: "degradation_over_time".into(),
        severity: Severity::Medium,
        title: crate::tr!(
            "With constant load, p95 rises steadily: from ~{} ms to ~{} ms over the run",
            "Con la carga constante, el p95 sube de forma sostenida: de ~{} ms a ~{} ms a lo largo de la corrida",
            round1(start),
            round1(end)
        ),
        step: culprit.map(|s| s.name.clone()),
        source: culprit.and_then(|s| s.source.clone()),
        window: Some(Window {
            from_s: points[0].t,
            to_s: points[points.len() - 1].t,
        }),
        evidence: json!({
            "p95_ms_trend_start": round1(start),
            "p95_ms_trend_end": round1(end),
            "r2": (r2 * 100.0).round() / 100.0,
            "p95_ms_by_second": points.iter().map(|p| p.p95).collect::<Vec<_>>(),
        }),
        causes: vec![
            crate::tr!(
                "Something grows with each request: a table or collection without an index, an unbounded cache, a queue.",
                "Algo crece con cada request: una tabla o colección sin índice, una caché sin límite, una cola."
            ),
            crate::tr!(
                "A memory leak that increases GC work.",
                "Fuga de memoria que aumenta el trabajo del GC."
            ),
            crate::tr!(
                "Resources that are not released (connections, handles) and run out little by little.",
                "Recursos que no se liberan (conexiones, handles) y se agotan de a poco."
            ),
        ],
    })
}

/// Cómo obtiene su token el escenario: decide qué decir de un 401 que aparece a mitad de corrida.
#[derive(Clone, Copy)]
enum Session {
    None,
    /// `setup`: un token para todos.
    Shared,
    /// `vu_setup` sin `vu_refresh`.
    PerVu,
    /// `vu_setup` con `vu_refresh`.
    Renewed,
}

impl Session {
    fn of(r: &RunResult) -> Self {
        match (&r.vu_setup, &r.vu_refresh) {
            (_, Some(_)) => Self::Renewed,
            (Some(_), None) => Self::PerVu,
            (None, None) if !r.setup.is_empty() => Self::Shared,
            _ => Self::None,
        }
    }

    /// Por qué vence la sesión y qué hacer, según cómo se obtuvo el token.
    fn expired(self, at: u32) -> Option<String> {
        Some(match self {
            Self::None => return None,
            Self::Shared => crate::tr!(
                "The `setup` token expired after ~{at} s, and it is a single one for everyone: move the login to `vu_setup` and add `vu_refresh` (ADR-011).",
                "El token de `setup` venció a los ~{at} s, y es uno solo para todos: pasá el login a `vu_setup` y agregá `vu_refresh` (ADR-011)."
            ),
            Self::PerVu => crate::tr!(
                "Each VU's token expired after ~{at} s: add `vu_refresh` (or `--refresh-every`) with `every` shorter than its lifetime minus the length of an iteration (ADR-011).",
                "El token de cada VU venció a los ~{at} s: agregá `vu_refresh` (o `--refresh-every`) con `every` menor que su vida menos lo que dura una iteración (ADR-011)."
            ),
            Self::Renewed => crate::tr!(
                "Tokens expire before `vu_refresh` renews them (after ~{at} s): lower `every` below their lifetime minus the length of an iteration, or check that the renewal returns a new token.",
                "Los tokens vencen antes de que `vu_refresh` los renueve (a los ~{at} s): bajá `every` por debajo de su vida menos lo que dura una iteración, o revisá que la renovación devuelva un token nuevo."
            ),
        })
    }
}

fn error_threshold(
    step: &StepResult,
    series: &[StepPoint],
    global: &[Point],
    session: Session,
) -> Option<Finding> {
    let rate = |p: &StepPoint| {
        if p.requests > 0 {
            p.errors as f64 / p.requests as f64
        } else {
            0.0
        }
    };
    let flags: Vec<bool> = series
        .iter()
        .map(|p| p.requests >= 5 && rate(p) >= ERROR_RATE_HIGH)
        .collect();
    let sustained = first_sustained(&flags)?;
    // Con pocas requests por segundo (pausas largas), los errores empiezan antes del primer
    // segundo que alcanza el mínimo: la ventana arranca en el primero que ya fallaba.
    let mut t = sustained;
    for i in (0..sustained).rev() {
        let p = &series[i];
        if p.requests == 0 {
            continue;
        }
        if rate(p) < ERROR_RATE_HIGH {
            break;
        }
        t = i;
    }
    let before: u64 = series[..t].iter().map(|p| p.requests).sum();
    let errors_before: u64 = series[..t].iter().map(|p| p.errors).sum();
    let from_start = before == 0 || errors_before as f64 / before as f64 >= ERROR_RATE_LOW;

    let codes: Vec<(&String, &u64)> = step
        .status_codes
        .iter()
        .filter(|(c, _)| c.as_str() >= "400")
        .collect();
    let dominant_code = codes
        .iter()
        .max_by_key(|(_, n)| **n)
        .map(|(c, _)| c.as_str());
    let dominant_failure = step
        .failures
        .iter()
        .max_by_key(|(_, n)| **n)
        .map(|(k, _)| *k);
    let offered_at = global.get(t).map_or(0, offered);
    // La tasa en toda la ventana: con pocas requests, la de un solo segundo es ruido.
    let (window_requests, window_errors) = series[t..]
        .iter()
        .fold((0, 0), |(r, e), p| (r + p.requests, e + p.errors));
    let rate_at = window_errors as f64 / window_requests.max(1) as f64;
    let expired = (dominant_code == Some("401") && !from_start)
        .then(|| session.expired(series[t].t))
        .flatten();

    let what = match (dominant_code, dominant_failure) {
        (Some(code), _) => crate::tr!("{code} responses", "respuestas {code}"),
        (None, Some(kind)) => crate::tr!(
            "{} failures",
            "fallas de tipo {}",
            serde_json::to_value(kind).unwrap().as_str().unwrap_or("?")
        ),
        _ => crate::tr!("errors", "errores"),
    };
    let title = if expired.is_some() {
        crate::tr!(
            "`{}` gets 401 from second {} on ({:.0}%): the session expired",
            "`{}` recibe 401 desde el segundo {} ({:.0}%): venció la sesión",
            step.name,
            series[t].t,
            rate_at * 100.0
        )
    } else if from_start {
        crate::tr!(
            "`{}` fails from the start ({what}, {:.0}%): it does not look like an effect of the load",
            "`{}` falla desde el inicio ({what}, {:.0}%): no parece un efecto de la carga",
            step.name,
            rate_at * 100.0
        )
    } else {
        crate::tr!(
            "`{}` starts failing at ~{offered_at} it/s: {what} ({:.0}% from second {})",
            "`{}` empieza a fallar con ~{offered_at} it/s: {what} ({:.0}% desde el segundo {})",
            step.name,
            rate_at * 100.0,
            series[t].t
        )
    };
    let mut causes: Vec<String> = match (dominant_code, dominant_failure) {
        (Some("429"), _) => vec![crate::tr!(
            "A rate limiter (in the application, the gateway or a provider) cuts off above a certain rate.",
            "Un rate limiter (de la aplicación, del gateway o de un proveedor) corta por encima de cierta tasa."
        )],
        (Some("502" | "503" | "504"), _) => vec![crate::tr!(
            "A proxy or load balancer cannot find an available backend: saturated backends or an exhausted proxy pool.",
            "Un proxy o balanceador no consigue un backend disponible: backends saturados o pool del proxy agotado."
        )],
        (Some(code), _) if code.starts_with('5') => vec![crate::tr!(
            "The application throws errors under load: internal timeouts, exhausted database pool, concurrency exceptions.",
            "La aplicación lanza errores bajo carga: timeouts internos, pool de base agotado, excepciones por concurrencia."
        )],
        (Some(code), _) if code.starts_with('4') => vec![crate::tr!(
            "Client errors that appear with the load: data that runs out (stock, IDs), concurrency validations, expiring tokens.",
            "Errores del cliente que aparecen con la carga: datos que se agotan (stock, IDs), validaciones de concurrencia, tokens que vencen."
        )],
        (None, Some(FailureKind::Timeout)) => vec![crate::tr!(
            "The server does not respond in time: requests queue beyond the timeout.",
            "El servidor no responde a tiempo: las requests hacen cola más allá del timeout."
        )],
        (None, Some(FailureKind::Connect | FailureKind::Reset)) => vec![crate::tr!(
            "Connection limit: socket backlog, file descriptor limit or proxy limit.",
            "Límite de conexiones: backlog del socket, límite de file descriptors o del proxy."
        )],
        (None, Some(FailureKind::Extract)) => vec![crate::tr!(
            "The response changes under load and the `extract` does not find the value (an error response?).",
            "La respuesta cambia bajo carga y el `extract` no encuentra el valor (¿una respuesta de error?)."
        )],
        _ => vec![],
    };
    if let Some(why) = expired {
        // Reemplaza a la causa genérica de los 4xx, que ya mencionaba los tokens.
        causes = vec![why];
    }
    // Si el servidor declaró su límite, el hallazgo lo dice con números.
    let limit = step
        .rate_limit
        .as_ref()
        .filter(|_| dominant_code == Some("429"));
    if let Some(l) = limit {
        let declared: Vec<String> = [
            l.policy().map(|p| {
                crate::tr!(
                    "it declares {p} (`RateLimit-Policy`)",
                    "declara {p} (`RateLimit-Policy`)"
                )
            }),
            l.retry_after()
                .map(|r| crate::tr!("it asks to wait with `{r}`", "pide esperar con `{r}`")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !declared.is_empty() {
            causes = vec![crate::tr!(
                "The server's rate limiter cuts off: {}. The limit is usually per key (IP, user or token): with a single IP and few users, the load reaches it sooner than real traffic would.",
                "El rate limiter del servidor corta: {}. El límite suele ser por clave (IP, usuario o token): con una sola IP y pocos usuarios, la carga lo alcanza antes que el tráfico real.",
                declared.join(" y ")
            )];
        }
    }
    if from_start {
        causes.insert(0, crate::tr!("A functional error in the scenario or the API (URL, data, auth): check it with `crabfall check`.", "Un error funcional del escenario o de la API (URL, datos, auth): revisalo con `crabfall check`."));
    }
    Some(Finding {
        id: "error_threshold".into(),
        severity: Severity::High,
        title,
        step: Some(step.name.clone()),
        source: step.source.clone(),
        window: Some(Window {
            from_s: series[t].t,
            to_s: series.last().map_or(series[t].t, |p| p.t),
        }),
        evidence: json!({
            "offered_iterations_per_s": offered_at,
            "error_rate_in_window": (rate_at * 1000.0).round() / 1000.0,
            "error_rate_before": if before > 0 { (errors_before as f64 / before as f64 * 1000.0).round() / 1000.0 } else { 0.0 },
            "status_codes": step.status_codes,
            "failures": step.failures,
            "error_samples": step.error_samples,
            "rate_limit": limit,
        }),
        causes,
    })
}

fn long_tail(step: &StepResult, settings: &Settings) -> Option<Finding> {
    let l = step.latency_ms?;
    if l.count < settings.min_requests(TAIL_MIN_REQUESTS)
        || l.p99 < l.p50 * TAIL_RATIO
        || l.p99 - l.p50 < settings.margin()
    {
        return None;
    }
    Some(Finding {
        id: "long_tail".into(),
        severity: Severity::Medium,
        title: crate::tr!(
            "`{}` has a long tail: p50 {} ms, p99 {} ms ({:.0}×) under steady load",
            "`{}` tiene cola larga: p50 {} ms, p99 {} ms ({:.0}×) con la carga estable",
            step.name,
            l.p50,
            l.p99,
            l.p99 / l.p50.max(0.001)
        ),
        step: Some(step.name.clone()),
        source: step.source.clone(),
        window: None,
        evidence: json!({ "latency_ms": l }),
        causes: vec![
            crate::tr!(
                "Some requests take a slow path: queries without an index for certain parameters, cache misses, occasional external calls.",
                "Algunas requests toman un camino lento: queries sin índice para ciertos parámetros, caché que falla, llamadas externas ocasionales."
            ),
            crate::tr!(
                "Runtime pauses (GC) or lock contention.",
                "Pausas del runtime (GC) o contención por un lock."
            ),
            crate::tr!(
                "New connections (TLS, pool) on a fraction of the requests.",
                "Conexiones nuevas (TLS, pool) en una fracción de las requests."
            ),
        ],
    })
}

/// El pool de conexiones es compartido y crece hasta la concurrencia: abrir una conexión
/// por VU es normal. Solo cuentan las que exceden ese tope, que se reabrieron.
fn new_connections(step: &StepResult, vus: u32, settings: &Settings) -> Option<Finding> {
    let connects = step.connect_ms.map_or(0, |c| c.count);
    let reopened = connects.saturating_sub(u64::from(vus));
    if step.requests < settings.min_requests(NEW_CONN_MIN_REQUESTS)
        || (reopened as f64) < step.requests as f64 * NEW_CONN_RATIO
    {
        return None;
    }
    let ratio = connects as f64 / step.requests as f64;
    Some(Finding {
        id: "new_connections".into(),
        severity: Severity::Medium,
        title: crate::tr!(
            "`{}` opens a new connection on {:.0}% of the requests ({connects} connections with {vus} VUs): they are not reused (keep-alive)",
            "`{}` abre conexión nueva en el {:.0}% de las requests ({connects} conexiones con {vus} VUs): no se reutilizan (keep-alive)",
            step.name,
            ratio * 100.0
        ),
        step: Some(step.name.clone()),
        source: step.source.clone(),
        window: None,
        evidence: json!({
            "requests": step.requests,
            "new_connections": connects,
            "vus": vus,
            "connect_ms": step.connect_ms,
            "tls_ms": step.tls_ms,
        }),
        causes: vec![
            crate::tr!(
                "The server responds with `Connection: close` or closes the connection after each response.",
                "El servidor responde con `Connection: close` o cierra la conexión después de cada respuesta."
            ),
            crate::tr!(
                "A proxy with keep-alive disabled or with a very short idle timeout.",
                "Un proxy con keep-alive deshabilitado o con un timeout de inactividad muy corto."
            ),
            crate::tr!(
                "Each new connection adds connect and TLS to the latency and uses up ports and file descriptors.",
                "Cada conexión nueva suma connect y TLS a la latencia y consume puertos y file descriptors."
            ),
        ],
    })
}

/// Dónde se va el tiempo de un paso lento (ADR-018): esperar el primer byte (el servidor),
/// leer el body (la respuesta o el enlace) o lo de antes de mandar (conseguir una conexión,
/// esperar desde el instante planificado). Las medianas no se suman exacto: alcanzan para
/// ver qué parte domina.
/// La ida y vuelta hasta el servidor: el connect TCP más rápido de la corrida (ADR-020). En
/// loopback es casi cero; contra un servidor lejano es parte de cada espera del primer byte.
/// Si la carga reusó las conexiones del login, sirve el connect de `vu_setup`.
fn round_trip(r: &RunResult) -> Option<f64> {
    let setup = r.vu_setup.iter().flat_map(|v| &v.steps);
    r.steps
        .iter()
        .filter_map(|s| s.connect_ms)
        .chain(setup.filter_map(|s| s.connect_ms))
        .map(|c| c.p50)
        .min_by(f64::total_cmp)
}

fn time_split(
    step: &StepResult,
    rtt: Option<f64>,
    saturated: bool,
    settings: &Settings,
) -> Option<Finding> {
    let (latency, ttfb, receive) = (step.latency_ms?, step.ttfb_ms?, step.receive_ms?);
    if latency.count < settings.min_requests(SPLIT_MIN_RESPONSES) || latency.p50 < SPLIT_MIN_P50_MS
    {
        return None;
    }
    let total = latency.p50;
    let waited = ttfb.p50.min(total);
    // Esperar el primer byte incluye una ida y vuelta por la red: eso no es del servidor.
    let network = rtt.unwrap_or(0.0).clamp(0.0, waited);
    let server = waited - network;
    let download = receive.p50.min(total - waited);
    let before = total - waited - download;
    let (part, ms) = [
        ("server", server),
        ("network", network),
        ("download", download),
        ("before_sending", before),
    ]
    .into_iter()
    .max_by(|a, b| a.1.total_cmp(&b.1))?;
    let share = ms / total;
    if share < SPLIT_DOMINANT || (part == "server" && saturated) {
        return None;
    }
    let per_request = |bytes: u64| bytes as f64 / step.requests.max(1) as f64;
    let (sent, received) = (
        per_request(step.bytes_sent),
        per_request(step.bytes_received),
    );
    let size = |bytes: f64| crate::upload::size(bytes as usize);
    let pct = share * 100.0;
    let name = &step.name;
    let (severity, title, causes) = match part {
        "download" => (
            Severity::Medium,
            crate::tr!(
                "`{name}` spends {pct:.0}% of its time receiving the body (p50 {ms:.0} of {total:.0} ms; {} per response): the response's size or the link, not the server's processing",
                "`{name}` pasa el {pct:.0}% de su tiempo recibiendo el body (p50 {ms:.0} de {total:.0} ms; {} por respuesta): el tamaño de la respuesta o el enlace, no lo que procesa el servidor",
                size(received)
            ),
            vec![
                crate::tr!(
                    "Large responses: pages without a limit, fields nobody uses, binary content that could be a link.",
                    "Respuestas grandes: páginas sin límite, campos que nadie usa, contenido binario que podría ser un enlace."
                ),
                crate::tr!(
                    "No compression: check that the server answers `content-encoding` to `accept-encoding: gzip, br`.",
                    "Sin compresión: revisá que el servidor responda `content-encoding` al `accept-encoding: gzip, br`."
                ),
                crate::tr!(
                    "The link between the generator and the server (Wi-Fi, VPN, plan), or a proxy that throttles.",
                    "El enlace entre el generador y el servidor (Wi-Fi, VPN, plan), o un proxy que limita."
                ),
                crate::tr!(
                    "The server writes the body as it generates it (a cursor, a slow stream): the first byte comes fast and the rest doesn't.",
                    "El servidor escribe el body a medida que lo genera (un cursor, un stream lento): el primer byte llega rápido y el resto no."
                ),
            ],
        ),
        "network" => (
            Severity::Info,
            crate::tr!(
                "`{name}` spends {pct:.0}% of its time on the round trip to the server (~{ms:.0} of {total:.0} ms, measured by the TCP connect): the distance, not the server, which answers in ~{server:.0} ms",
                "`{name}` pasa el {pct:.0}% de su tiempo en la ida y vuelta hasta el servidor (~{ms:.0} de {total:.0} ms, medida con el connect TCP): la distancia, no el servidor, que responde en ~{server:.0} ms"
            ),
            vec![
                crate::tr!(
                    "To measure the server, generate the load from the same region or network.",
                    "Para medir el servidor, generá la carga desde la misma región o red."
                ),
                crate::tr!(
                    "This is what users that far away see: a closer region or a CDN lowers it; the code doesn't.",
                    "Es lo que ven los usuarios a esa distancia: una región más cerca o una CDN lo bajan; el código no."
                ),
            ],
        ),
        "before_sending" => (
            Severity::Medium,
            crate::tr!(
                "`{name}` spends {pct:.0}% of its time before sending the request (p50 {ms:.0} of {total:.0} ms): getting a connection or waiting its turn, not the server",
                "`{name}` pasa el {pct:.0}% de su tiempo antes de mandar el request (p50 {ms:.0} de {total:.0} ms): conseguir una conexión o esperar su turno, no el servidor"
            ),
            vec![
                crate::tr!(
                    "New connections on many requests: connect and TLS add up (see `new_connections`, keep-alive).",
                    "Conexiones nuevas en muchas requests: connect y TLS suman (ver `new_connections`, keep-alive)."
                ),
                crate::tr!(
                    "Slow DNS or TLS: `dns_ms` and `tls_ms` in the step's metrics.",
                    "DNS o TLS lentos: `dns_ms` y `tls_ms` en las métricas del paso."
                ),
                crate::tr!(
                    "The generator can't keep up (look for `invalid_result`), or the machine running Crabfall is busy.",
                    "El generador no da abasto (buscá `invalid_result`), o la máquina que corre Crabfall está ocupada."
                ),
            ],
        ),
        _ => {
            let net = if network >= 1.0 {
                crate::tr!(
                    ", without the ~{network:.0} ms round trip",
                    ", sin los ~{network:.0} ms de ida y vuelta"
                )
            } else {
                String::new()
            };
            if sent >= SPLIT_UPLOAD_BYTES {
                // El reloj del primer byte corre mientras sale el body: no se separa del handler.
                return Some(split_finding(
                    step,
                    Severity::Info,
                    crate::tr!(
                        "`{name}` spends {pct:.0}% of its time between sending {} and the first byte (p50 {ms:.0} of {total:.0} ms{net}): uploading the body over the link, or the handler",
                        "`{name}` pasa el {pct:.0}% de su tiempo entre mandar {} y el primer byte (p50 {ms:.0} de {total:.0} ms{net}): subir el body por el enlace, o el handler",
                        size(sent)
                    ),
                    vec![
                        crate::tr!(
                            "The generator's upstream link: {} per request takes time to leave; compare with a small file.",
                            "La subida del enlace del generador: {} por request tarda en salir; compará con un archivo chico.",
                            size(sent)
                        ),
                        crate::tr!(
                            "What the handler does with the body: hashing, writing to disk or to a bucket.",
                            "Lo que hace el handler con el body: hash, escribirlo en disco o en un bucket."
                        ),
                    ],
                    (
                        part, total, server, network, download, before, share, sent, received,
                    ),
                ));
            }
            (
                Severity::Info,
                crate::tr!(
                    "`{name}` spends {pct:.0}% of its time waiting for the server's first byte (p50 {ms:.0} of {total:.0} ms{net}): the time is in the handler and what it calls",
                    "`{name}` pasa el {pct:.0}% de su tiempo esperando el primer byte del servidor (p50 {ms:.0} de {total:.0} ms{net}): el tiempo está en el handler y en lo que llama"
                ),
                vec![
                    crate::tr!(
                        "Queries: missing indexes, N+1, a big `count(*)`; look at the step's `source`.",
                        "Queries: índices que faltan, N+1, un `count(*)` grande; mirá el `source` del paso."
                    ),
                    crate::tr!(
                        "Calls to other services, or CPU work in the handler (hashing, serialization).",
                        "Llamadas a otros servicios, o trabajo de CPU en el handler (hashing, serialización)."
                    ),
                ],
            )
        }
    };
    Some(split_finding(
        step,
        severity,
        title,
        causes,
        (
            part, total, server, network, download, before, share, sent, received,
        ),
    ))
}

/// (parte dominante, total, servidor, red, descarga, antes de mandar, parte, enviado, recibido)
type Split = (&'static str, f64, f64, f64, f64, f64, f64, f64, f64);

fn split_finding(
    step: &StepResult,
    severity: Severity,
    title: String,
    causes: Vec<String>,
    (part, total, server, network, download, before, share, sent, received): Split,
) -> Finding {
    Finding {
        id: "time_split".into(),
        severity,
        title,
        step: Some(step.name.clone()),
        source: step.source.clone(),
        window: None,
        evidence: json!({
            "dominant": part,
            "latency_p50_ms": total,
            "server_p50_ms": server,
            "network_p50_ms": network,
            "download_p50_ms": download,
            "before_sending_p50_ms": before,
            "dominant_share": share,
            "bytes_sent_per_request": sent.round(),
            "bytes_received_per_request": received.round(),
        }),
        causes,
    }
}

/// Con VUs fijos la concurrencia no cambia: el throughput sale plano esté sano o saturado el
/// servidor, y la latencia es siempre VUs ÷ throughput (ley de Little). No hay un "antes"
/// contra el cual comparar, así que en lugar de adivinar se dice qué falta (ADR-018).
fn fixed_concurrency(r: &RunResult, vus: u32) -> Option<Finding> {
    let (step, p50) = r
        .steps
        .iter()
        .filter_map(|s| Some((s, s.latency_ms?.p50)))
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    if p50 < FIXED_SLOW_P50_MS {
        return None;
    }
    let rate = r.totals.iteration_rate;
    Some(Finding {
        id: "fixed_concurrency".into(),
        severity: Severity::Info,
        title: crate::tr!(
            "With {vus} fixed VUs the run did {rate:.1} it/s with `{}` at p50 {p50:.0} ms: a closed model can't show whether that's the limit",
            "Con {vus} VUs fijos la corrida hizo {rate:.1} it/s con `{}` en p50 {p50:.0} ms: un modelo cerrado no puede mostrar si ese es el límite",
            step.name
        ),
        step: Some(step.name.clone()),
        source: step.source.clone(),
        window: None,
        evidence: json!({
            "vus": vus,
            "iterations_per_s": rate,
            "latency_p50_ms": p50,
        }),
        causes: vec![
            crate::tr!(
                "Repeat it with a rate ramp to find the breaking point: `--executor ramping_rate --start-rate 1/s --stages <rate>/s:2m --max-vus <vus>`.",
                "Repetila con una rampa de tasa para encontrar el punto de quiebre: `--executor ramping_rate --start-rate 1/s --stages <tasa>/s:2m --max-vus <vus>`."
            ),
            crate::tr!(
                "If the server is the limit, more VUs only add queue: latency grows and the throughput doesn't (Little's law).",
                "Si el servidor es el límite, más VUs solo suman cola: la latencia crece y el throughput no (ley de Little)."
            ),
        ],
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        load::Segment,
        metrics::{Percentiles, Point, Series, StepResult, Totals},
    };

    fn result(lag_p99: f64) -> RunResult {
        let lag = Percentiles {
            count: 100,
            mean: 1.0,
            p50: 1.0,
            p90: 1.0,
            p95: 1.0,
            p99: lag_p99,
            p999: lag_p99,
            max: lag_p99,
        };
        RunResult {
            passed: true,
            duration_s: 1.0,
            stopped_at_s: None,
            data_exhausted: None,
            aborted: None,
            setup: vec![],
            vu_setup: None,
            vu_refresh: None,
            totals: Totals::default(),
            thresholds: vec![],
            scheduler_lag_ms: Some(lag),
            steps: vec![],
            warnings: vec![],
            diagnosis: None,
            findings: vec![],
            series: Series::default(),
        }
    }

    fn load() -> LoadPlan {
        let s = Segment {
            from: 10.0,
            to: 10.0,
            duration: Duration::from_secs(1),
        };
        LoadPlan::Open {
            ramping: false,
            segments: vec![s],
            max_vus: 1,
            graceful_stop: Duration::ZERO,
        }
    }

    #[test]
    fn late_generator_invalidates_the_result() {
        let findings = diagnose(&load(), &result(12.0), &Settings::default());
        assert_eq!(findings[0].id, "invalid_result");
        assert!(diagnose(&load(), &result(2.0), &Settings::default()).is_empty());
    }

    fn pct(p50: f64, mean: f64) -> Percentiles {
        Percentiles {
            count: 600,
            mean,
            p50,
            p90: p50,
            p95: p50,
            p99: p50,
            p999: p50,
            max: p50,
        }
    }

    /// Un paso con las medianas dadas; `connect` solo si abrió conexiones.
    fn step(
        name: &str,
        latency: f64,
        ttfb: f64,
        receive: f64,
        connect: Option<f64>,
        sent: u64,
    ) -> StepResult {
        StepResult {
            name: name.into(),
            flow: "main".into(),
            method: "GET".into(),
            url: "/".into(),
            tags: vec![],
            source: None,
            requests: 600,
            bytes_sent: sent * 600,
            bytes_received: 900 * 600,
            failed: 0,
            non_2xx: 0,
            status_codes: Default::default(),
            failures: Default::default(),
            error_samples: vec![],
            checks: vec![],
            latency_ms: Some(pct(latency, latency)),
            ttfb_ms: Some(pct(ttfb, ttfb)),
            receive_ms: Some(pct(receive, receive)),
            connect_ms: connect.map(|c| pct(c, c)),
            tls_ms: None,
            dns_ms: None,
            rate_limit: None,
        }
    }

    fn split(steps: Vec<StepResult>) -> Vec<Finding> {
        let mut r = result(1.0);
        r.steps = steps;
        let rtt = round_trip(&r);
        r.steps
            .iter()
            .filter_map(|s| time_split(s, rtt, false, &Settings::default()))
            .collect()
    }

    /// `browse` contra Oracle (13 dic 2026): de 62 ms, 42 son la ida y vuelta.
    #[test]
    fn far_server_puts_the_round_trip_in_the_network() {
        let f = split(vec![
            step("health", 43.0, 42.0, 0.0, Some(42.3), 200),
            step("search", 62.4, 60.8, 0.0, None, 200),
        ]);
        assert_eq!(f.len(), 1, "{f:#?}");
        assert_eq!(f[0].evidence["dominant"], "network");
        assert!((f[0].evidence["server_p50_ms"].as_f64().unwrap() - 18.5).abs() < 0.1);
    }

    #[test]
    fn on_loopback_the_server_still_dominates() {
        let f = split(vec![step("think", 121.0, 120.5, 0.1, Some(0.1), 200)]);
        assert_eq!(f[0].evidence["dominant"], "server");
        assert!(f[0].title.contains("handler"), "{}", f[0].title);
    }

    /// `upload_file` contra Oracle: el reloj del primer byte corre mientras sale 1 MB.
    #[test]
    fn a_big_upload_does_not_blame_only_the_handler() {
        let f = split(vec![step(
            "upload_file",
            178.6,
            178.3,
            0.0,
            Some(42.3),
            1 << 20,
        )]);
        assert_eq!(f[0].evidence["dominant"], "server");
        // El título nombra lo que se sube y las causas empiezan por el enlace, no por las queries.
        assert!(f[0].title.contains("1.0 MB"), "{}", f[0].title);
        assert_eq!(f[0].causes.len(), 2, "{:?}", f[0].causes);
    }

    /// `upload` en rampa contra Oracle: 50 VUs, ~6 it/s sostenidas, pausas de 1-2 s por paso.
    fn pool_run(waiting_ms: f64) -> RunResult {
        let mut r = result(1.0);
        r.totals.planned = 270;
        r.totals.started = 251;
        r.totals.dropped = 19;
        let mut s = step("upload_file", waiting_ms, waiting_ms, 0.0, None, 0);
        s.requests = 251;
        r.steps = vec![s];
        r.series.points = (0..60)
            .map(|t| Point {
                t,
                started: if t < 40 { 1 + u64::from(t) / 8 } else { 6 },
                dropped: u64::from(t >= 40 && t % 3 == 0),
                requests: 12,
                errors: 0,
                bytes_sent: 0,
                bytes_received: 0,
                p50: Some(150.0),
                p95: Some(250.0),
                p99: Some(300.0),
            })
            .collect();
        r
    }

    #[test]
    fn dropped_iterations_with_idle_vus_point_at_max_vus() {
        let f = vus_exhausted(&pool_run(300.0), &pool_run(300.0).series.points, 50, 0).unwrap();
        assert_eq!(f.evidence["iteration_s"], 8.33);
        // 7 it/s pico × 8,33 s × 1,2
        assert_eq!(f.evidence["vus_needed"], 70);
        assert!(f.causes[0].contains("--max-vus 70"), "{:?}", f.causes);
    }

    /// El mismo `upload`, con 20 de 50 VUs frenados por el rate limit del login: cargan 30.
    #[test]
    fn vus_lost_in_setup_come_first_in_the_causes() {
        let r = pool_run(300.0);
        let f = vus_exhausted(&r, &r.series.points, 30, 20).unwrap();
        assert_eq!(f.evidence["iteration_s"], 5.0);
        assert_eq!(f.evidence["vus_lost_in_setup"], 20);
        assert_eq!(f.causes.len(), 3);
        assert!(f.causes[0].contains("vu_setup"), "{:?}", f.causes);
    }

    #[test]
    fn dropped_iterations_with_busy_vus_are_the_server() {
        // Cada iteración pasa 7 s esperando: los VUs están en el servidor, no en pausas.
        assert!(vus_exhausted(&pool_run(7000.0), &pool_run(7000.0).series.points, 50, 0).is_none());
    }

    #[test]
    fn trend_fits_a_line() {
        let (start, end, r2) =
            trend(&[(0.0, 10.0), (1.0, 20.0), (2.0, 30.0), (3.0, 40.0)]).unwrap();
        assert!(
            (start - 10.0).abs() < 1e-9 && (end - 40.0).abs() < 1e-9 && (r2 - 1.0).abs() < 1e-9
        );
        assert!(trend(&[(0.0, 5.0), (1.0, 5.0), (2.0, 5.0), (3.0, 5.0)]).is_none());
    }
}
