use anyhow::{anyhow, Result};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub(crate) async fn run_bench_origin(listen: &str) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    // Incompressible pseudo-random 8 MiB payload (realistic HTTPS/TLS ciphertext & media)
    let mut rng_buf = vec![0u8; 8 * 1024 * 1024];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for chunk in rng_buf.as_chunks_mut::<8>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    let bulk8m = std::sync::Arc::new(rng_buf);
    let html2m = std::sync::Arc::new(
        "<html><body><article><h1>SkyMux Satellite Benchmark</h1><p>Structured HTML/JSON payload for wire compression proof.</p></article></body></html>\n"
            .repeat(14_000)
            .into_bytes(),
    );
    let api_body = std::sync::Arc::new(b"{\"ok\":true,\"service\":\"skymux-bench\"}\n".to_vec());

    loop {
        let (mut s, _) = listener.accept().await?;
        let _ = s.set_nodelay(true);
        let b8 = bulk8m.clone();
        let h2 = html2m.clone();
        let api = api_body.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let Ok(n) = s.read(&mut buf).await else {
                return;
            };
            if n == 0 {
                return;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/api");
            let body: &[u8] = match path {
                "/bulk8m" => &b8,
                "/html2m" => &h2,
                _ => &api,
            };
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(body).await;
            let _ = s.shutdown().await;
        });
    }
}

async fn socks5_http_get(socks: &str, host: &str, port: u16, path: &str) -> Result<usize> {
    let mut s = TcpStream::connect(socks).await?;
    let _ = s.set_nodelay(true);
    s.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut rep = [0u8; 2];
    s.read_exact(&mut rep).await?;
    if rep != [0x05, 0x00] {
        return Err(anyhow!("socks5 auth rejected"));
    }
    let mut req = Vec::with_capacity(7 + host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host.len() as u8]);
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;
    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr).await?;
    if hdr[1] != 0x00 {
        return Err(anyhow!("socks5 connect failed: {}", hdr[1]));
    }
    match hdr[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            s.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            let mut skip = vec![0u8; l[0] as usize + 2];
            s.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            s.read_exact(&mut skip).await?;
        }
        _ => return Err(anyhow!("bad socks5 atyp")),
    }
    let http_req =
        format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(http_req.as_bytes()).await?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        let n = s.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

pub(crate) async fn run_bench_load(
    socks: &str,
    origin_host: &str,
    origin_port: u16,
    path: &str,
    concurrency: usize,
    requests: usize,
) -> Result<()> {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(requests);
    for _ in 0..requests {
        let permit = sem.clone().acquire_owned().await?;
        let s = socks.to_string();
        let h = origin_host.to_string();
        let p = path.to_string();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let st = Instant::now();
            let res = socks5_http_get(&s, &h, origin_port, &p).await;
            (res, st.elapsed().as_secs_f64() * 1000.0)
        }));
    }
    let mut ok = 0usize;
    let mut bytes = 0usize;
    let mut lats = Vec::new();
    for jh in handles {
        if let Ok((Ok(n), ms)) = jh.await {
            ok += 1;
            bytes += n;
            lats.push(ms);
        }
    }
    let wall_s = t0.elapsed().as_secs_f64();
    lats.sort_by(|a, b| a.total_cmp(b));
    let p50 = lats.get(lats.len() / 2).copied().unwrap_or(0.0);
    let p95 = lats
        .get(((lats.len().saturating_sub(1)) * 95) / 100)
        .copied()
        .unwrap_or(0.0);
    let mb_s = (bytes as f64 / (1024.0 * 1024.0)) / wall_s.max(1e-6);
    let rps = ok as f64 / wall_s.max(1e-6);
    let out = serde_json::json!({
        "ok": ok,
        "total": requests,
        "bytes": bytes,
        "wall_ms": (wall_s * 1000.0 * 10.0).round() / 10.0,
        "mb_per_sec": (mb_s * 10.0).round() / 10.0,
        "req_per_sec": (rps * 10.0).round() / 10.0,
        "p50_ms": (p50 * 10.0).round() / 10.0,
        "p95_ms": (p95 * 10.0).round() / 10.0,
    });
    println!("{out}");
    Ok(())
}
