use std::fs;
use std::process::Command;

#[test]
fn adapter_emits_valid_json_and_ppm() {
    let dir = std::env::temp_dir().join(format!("velopdf_arena_test_{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let pdf_path = dir.join("sample.pdf");
    let prefix = dir.join("out");

    let pdf_bytes = velopdf_engine::build_simple_pdf(200.0, 100.0, b"0 1 0 rg 0 0 200 100 re f");
    fs::write(&pdf_path, &pdf_bytes).unwrap();

    let exe = env!("CARGO_BIN_EXE_velopdf-arena");
    let output = Command::new(exe)
        .arg(&pdf_path)
        .arg("100")
        .arg(&prefix)
        .arg("1")
        .output()
        .expect("failed to execute velopdf-arena");

    assert!(
        output.status.success(),
        "exit={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "unexpected stdout: {stdout}");
    assert!(lines[0].contains("\"paso\":\"motor\""), "line0={}", lines[0]);
    assert!(lines[1].contains("\"paso\":\"abrir\"") && lines[1].contains("\"paginas\":1"), "line1={}", lines[1]);
    assert!(lines[2].contains("\"paso\":\"pagina\"") && lines[2].contains("\"px\":[100,50]"), "line2={}", lines[2]);

    let ppm_path = dir.join("out_p1.ppm");
    let ppm = fs::read(&ppm_path).unwrap();
    let header = b"P6\n100 50\n255\n";
    assert!(ppm.starts_with(header));
    assert_eq!(ppm.len(), header.len() + 100 * 50 * 3);
    // Center pixel should be pure green (0, 255, 0)
    let center_off = header.len() + (25 * 100 + 50) * 3;
    assert_eq!(&ppm[center_off..center_off + 3], &[0, 255, 0]);

    let _ = fs::remove_dir_all(&dir);
}
