mod common;

use std::sync::Mutex;

static ENV: Mutex<()> = Mutex::new(());

#[tokio::test]
async fn guide_is_public_and_served_from_disk() {
    let _g = ENV.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("g.md");
    std::fs::write(&file, "# hello guide").unwrap();
    std::env::set_var("ROUTER_GUIDE_PATH", &file);
    let app = common::spawn_app().await;

    // No Authorization header: the guide is public.
    let r = reqwest::get(format!("{}/v1/guide", app.base_url)).await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers()["content-type"].to_str().unwrap().starts_with("text/markdown"));
    assert_eq!(r.text().await.unwrap(), "# hello guide");

    std::env::set_var("ROUTER_GUIDE_PATH", dir.path().join("missing.md"));
    let r = reqwest::get(format!("{}/v1/guide", app.base_url)).await.unwrap();
    assert_eq!(r.status(), 404);
    std::env::remove_var("ROUTER_GUIDE_PATH");
}
