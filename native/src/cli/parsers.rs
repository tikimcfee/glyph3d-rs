use glyph_text::fold;

/// `--wrap-mode` -> the layout parameter. Delegates to WrapMode's FromStr implementation.
pub fn parse_wrap_mode(s: &str) -> fold::WrapMode {
    s.parse()
        .unwrap_or_else(|e| panic!("--wrap-mode: {e} (clap should have refused it)"))
}

/// `--z-wrap-spacing` validation, run by clap at parse time. NaN must be
/// refused HERE, not left to `ItemParams::validate` at the layout seam:
/// clap's error names the flag and the value; the seam's panic would name
/// neither. Negative means the staircase steps FORWARD through the page
/// plane, which no baseline has ever rendered; refuse it rather than gate
/// nothing on a geometry nobody has looked at. 0 is legitimate — the
/// documented flat layout (`RepoParams::z_wrap_spacing`).
pub fn parse_z_wrap_spacing(s: &str) -> Result<f64, String> {
    let v: f64 = s
        .parse()
        .map_err(|_| format!("--z-wrap-spacing: {s:?} is not a number"))?;
    if !v.is_finite() || v < 0.0 {
        return Err(format!(
            "--z-wrap-spacing: {v} is out of domain (need a finite value >= 0)"
        ));
    }
    Ok(v)
}

/// `--tab-width N`: tab stops every N display cells (`fold::TabWidth`,
/// 2026-10-11), refused outside 1..=64 with the flag named.
pub fn parse_tab_width(s: &str) -> Result<fold::TabWidth, String> {
    s.parse().map_err(|e| format!("--tab-width: {e}"))
}

/// Parse strategy string into `Strategy`.
pub fn parse_strategy(s: &str) -> glyph_layout::repo::Strategy {
    s.parse()
        .unwrap_or_else(|e| panic!("--repo-engine: {e} (clap should have refused it)"))
}

/// `--cluster-mode` -> the layout parameter. Delegates to ClusterMode's FromStr.
pub fn parse_cluster_mode(s: &str) -> fold::ClusterMode {
    s.parse()
        .unwrap_or_else(|e| panic!("--cluster-mode: {e} (clap should have refused it)"))
}

/// `--layout-mode` -> the layout parameter. Delegates to RepoLayoutMode's FromStr.
pub fn parse_layout_mode(s: &str) -> glyph_layout::repo::RepoLayoutMode {
    s.parse()
        .unwrap_or_else(|e| panic!("--layout-mode: {e} (clap should have refused it)"))
}

/// Parse comma-separated RGBA float string into `[f32; 4]`
pub fn parse_rgba(s: &str) -> Result<[f32; 4], String> {
    let clean = s
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_matches('"');
    let parts: Vec<&str> = clean.split(',').map(|p| p.trim()).collect();
    if parts.len() != 4 {
        return Err(format!(
            "expected 4 comma-separated floats [r,g,b,a], got '{s}'"
        ));
    }
    let mut out = [0.0f32; 4];
    for (i, p) in parts.iter().enumerate() {
        out[i] = p
            .parse::<f32>()
            .map_err(|e| format!("invalid float '{p}': {e}"))?;
    }
    Ok(out)
}

/// Parse `COLSxROWS` (e.g. `80x24`) for `--wall-size`.
pub fn parse_wall_size(s: &str) -> Result<(u16, u16), String> {
    let Some((c, r)) = s.split_once(['x', 'X']) else {
        return Err(format!(
            "--wall-size: expected COLSxROWS (e.g. 80x24), got {s:?}"
        ));
    };
    let cols: u16 = c
        .trim()
        .parse()
        .map_err(|_| format!("--wall-size: invalid column count in {s:?}"))?;
    let rows: u16 = r
        .trim()
        .parse()
        .map_err(|_| format!("--wall-size: invalid row count in {s:?}"))?;
    if cols == 0 || rows == 0 {
        return Err(format!(
            "--wall-size: cols and rows must both be >= 1, got {cols}x{rows}"
        ));
    }
    Ok((cols, rows))
}

#[cfg(feature = "wgpu")]
/// Parse windowed present mode string.
pub fn parse_present_mode(s: &str) -> wgpu::PresentMode {
    let mode: crate::launch_config::PresentMode = s
        .parse()
        .unwrap_or_else(|e| panic!("--present-mode: {e} (clap should have refused it)"));
    mode.into()
}
