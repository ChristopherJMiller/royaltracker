//! Credential-free probe of what answers Princess requests: Akamai's edge or
//! Princess's own services. Sends no login name, password or token.
//! nix develop -c cargo run -p royaltracker-api --example probe_princess_edge

use royaltracker_api::princess::PCL_CLIENT_ID;
use royaltracker_api::{build_emulated_client, DEFAULT_USER_AGENT};
use std::time::Duration;

const LOGIN_URL: &str = "https://gw.api.princess.com/pcl-web/internal/guest/p1.0/login";
const SCHEDULE_URL: &str = "https://gw.api.princess.com/pcl-web/internal/resdb/p1.0/products?agencyCountry=US&cruiseType=C&voyageStatus=A&webDisplay=Y&promoFilter=all&light=false";

fn kind(status: u16, body: &str) -> String {
    let t = body.trim_start();
    if t.starts_with('{') || t.starts_with('[') {
        let mut s: String = t.chars().take(160).collect();
        if s.to_ascii_lowercase().contains("token") {
            s = "<json mentioning a token, not shown>".into();
        }
        return format!("{status} JSON {s}");
    }
    if t.contains("Access Denied") {
        let r = t
            .split("Reference")
            .nth(1)
            .map(|x| {
                x.replace("&#32;", " ")
                    .replace("&#35;", "#")
                    .replace("&#46;", ".")
            })
            .map(|x| x.split(['\n', '<']).next().unwrap_or("").trim().to_string())
            .unwrap_or_default();
        return format!("{status} AKAMAI Access Denied {r}");
    }
    let s: String = t.chars().take(100).collect::<String>().replace('\n', " ");
    format!("{status} OTHER {} bytes: {s}", body.len())
}

async fn show(label: &str, r: Result<wreq::Response, wreq::Error>) {
    match r {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let cookies: Vec<String> = resp
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .filter_map(|v| v.split('=').next().map(str::to_string))
                .collect();
            let server = resp
                .headers()
                .get("server")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_string();
            let body = resp.text().await.unwrap_or_default();
            println!(
                "{label:<34} {}  [server={server} set-cookie={cookies:?}]",
                kind(status, &body)
            );
        }
        Err(e) => println!("{label:<34} ERROR {e}"),
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
}

fn login_post(c: &wreq::Client, ua: &str) -> wreq::RequestBuilder {
    // The tracker's login request minus the Authorization header.
    c.post(LOGIN_URL)
        .header("User-Agent", ua)
        .header("Accept", "*/*")
        .header("Content-Type", "application/json")
        .header("BookingCompany", "PC")
        .header("ProductCompany", "PC")
        .header("ReqSrc", "W")
        .header("pcl-client-id", PCL_CLIENT_ID)
        .header("Origin", "https://www.princess.com")
        .header("Referer", "https://www.princess.com/")
        .header(
            "AppId",
            r#"{"env":"prod","migration":"N","sessionId":"00000000-0000-4000-8000-000000000000"}"#,
        )
        .body("")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ua = DEFAULT_USER_AGENT;
    let warm = |c: &wreq::Client, host: &str| {
        c.get(format!("https://{host}/"))
            .header("User-Agent", ua)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.9")
    };

    println!("== Chrome-emulated client, warmed up like the tracker");
    let c = build_emulated_client()?;
    show(
        "GET www.princess.com/",
        warm(&c, "www.princess.com").send().await,
    )
    .await;
    show(
        "GET gw.api schedule (guest)",
        c.get(SCHEDULE_URL)
            .header("User-Agent", ua)
            .header("Accept", "application/json")
            .header("BookingCompany", "PC")
            .header("ProductCompany", "PC")
            .header("pcl-client-id", PCL_CLIENT_ID)
            .header("Origin", "https://www.princess.com")
            .header("Referer", "https://www.princess.com/")
            .send()
            .await,
    )
    .await;
    show(
        "POST login, no credentials",
        login_post(&c, ua).send().await,
    )
    .await;
    show(
        "OPTIONS login (CORS preflight)",
        c.request(wreq::Method::OPTIONS, LOGIN_URL)
            .header("User-Agent", ua)
            .header("Origin", "https://www.princess.com")
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "authorization,appid,bookingcompany,content-type,pcl-client-id,productcompany,reqsrc")
            .send()
            .await,
    )
    .await;

    println!("== Chrome-emulated client, no warm-up (no Akamai cookies)");
    let cold = build_emulated_client()?;
    show(
        "POST login, no credentials",
        login_post(&cold, ua).send().await,
    )
    .await;

    println!("== okhttp (Android app) TLS fingerprint");
    let app = wreq::Client::builder()
        .emulation(
            wreq_util::Emulation::builder()
                .profile(wreq_util::Profile::OkHttp4_12)
                .platform(wreq_util::Platform::Android)
                .build(),
        )
        .timeout(Duration::from_secs(30))
        .build()?;
    show(
        "POST login, no credentials",
        login_post(&app, "okhttp/4.12.0").send().await,
    )
    .await;
    Ok(())
}
