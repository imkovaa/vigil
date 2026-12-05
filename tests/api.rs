//! Bout en bout : serveur HTTP réel, envoi de métriques et de journaux, requêtes,
//! puis redémarrage sur le même dossier de données.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use vigil::app::{App, Config};
use vigil::http;

fn start(data: &std::path::Path) -> (String, Arc<App>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let app = App::new(Config {
        listen: addr.clone(),
        data: Some(data.to_path_buf()),
        ..Config::default()
    })
    .unwrap();
    let a = app.clone();
    std::thread::spawn(move || http::serve(listener, Arc::new(move |r| a.handle(r)), 4));
    (format!("http://{addr}"), app)
}

fn get(url: &str) -> (u16, String) {
    let (s, b) = http::get(url, Duration::from_secs(5)).unwrap();
    (s, String::from_utf8(b).unwrap())
}

fn post(url: &str, body: &str) -> String {
    let (s, b) = http::post(url, "text/plain", body.as_bytes(), Duration::from_secs(5)).unwrap();
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&b));
    String::from_utf8(b).unwrap()
}

#[test]
fn push_query_logs_and_restart() {
    let dir = std::env::temp_dir().join(format!("vigil-api-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let now = vigil::util::now_ms();
    {
        let (base, app) = start(&dir);
        let mut body = String::new();
        for i in 0..=60 {
            let t = now - 60_000 + i * 1000;
            body.push_str(&format!(
                "jobs_total{{queue=\"mail\"}} {} {t}\njobs_total{{queue=\"sms\"}} {} {t}\n",
                i * 2,
                i
            ));
        }
        assert!(post(&format!("{base}/api/v1/push?job=worker"), &body).contains("\"accepted\":122"));

        let q = |query: &str| {
            get(&format!(
                "{base}/api/v1/query?query={}",
                query
                    .replace(' ', "%20")
                    .replace('[', "%5B")
                    .replace(']', "%5D")
                    .replace('"', "%22")
                    .replace('{', "%7B")
                    .replace('}', "%7D")
            ))
        };
        let (status, out) = q("sum(rate(jobs_total[30s]))");
        assert_eq!(status, 200);
        assert!(out.contains("\"resultType\":\"vector\""), "{out}");
        // Dernière chaîne du JSON : la valeur de l'unique échantillon.
        let v: f64 = out.rsplit('"').nth(1).unwrap().parse().unwrap();
        assert!((v - 3.0).abs() < 0.01, "rate = {v} in {out}");
        let (_, out) = q("jobs_total{queue=\"mail\", job=\"worker\"}");
        assert!(out.contains("\"120\""), "{out}");
        let (status, out) = q("rate(jobs_total)");
        assert_eq!(status, 400);
        assert!(out.contains("range vector"), "{out}");

        let (_, out) = get(&format!(
            "{base}/api/v1/query_range?query=jobs_total&start={}&end={}&step=10s",
            (now - 60_000) / 1000,
            now / 1000
        ));
        assert!(
            out.contains("\"matrix\"") && out.matches("\"metric\"").count() == 2,
            "{out}"
        );
        let (_, out) = get(&format!("{base}/api/v1/label/queue/values"));
        assert!(out.contains("[\"mail\",\"sms\"]"), "{out}");

        post(
            &format!("{base}/api/v1/logs?service=billing"),
            "level=error msg=\"card declined for order 42\"\nlevel=info msg=\"invoice sent\"\n",
        );
        let (_, out) = get(&format!(
            "{base}/api/v1/logs?query=%7Blevel%3D%22error%22%7D%20declined"
        ));
        assert!(
            out.contains("card declined for order 42") && !out.contains("invoice"),
            "{out}"
        );

        let (_, metrics) = get(&format!("{base}/metrics"));
        assert!(
            metrics.contains("vigil_series ")
                && metrics.contains("vigil_log_lines_total{level=\"error\",service=\"billing\"} 1"),
            "{metrics}"
        );
        assert_eq!(get(&format!("{base}/nope")).0, 404);
        let (_, page) = get(&format!("{base}/"));
        assert!(page.contains("<title>vigil</title>"));
        app.persist().unwrap();
    }
    // Redémarrage : métriques (instantané) et journaux (fichier) sont relus.
    let (base, _app) = start(&dir);
    let (_, out) = get(&format!("{base}/api/v1/query?query=count(jobs_total)"));
    assert!(out.contains("\"2\""), "{out}");
    let (_, out) = get(&format!("{base}/api/v1/logs?query=invoice"));
    assert!(out.contains("invoice sent"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}
