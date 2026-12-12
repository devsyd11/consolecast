//! Spots the console's own "Remote Play connected" notification in a decoded
//! picture, so it can be kept off the live stream for as long as it's shown.
//! The PS5 can leave it up for over 10 s, or show it late when another
//! notification is in front of it, so a fixed timer alone lets it through.
//!
//! The notification is a dark grey, nearly opaque panel at the top centre of
//! the picture, with white text and an icon on it.

/// Brightest channel of a colourless pixel (not black, not coloured), or None.
fn grey(p: &[u8]) -> Option<i32> {
    let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
    let hi = r.max(g).max(b);
    (hi >= 14 && hi - r.min(g).min(b) <= 16).then_some(hi)
}

/// A pixel of the dark grey panel itself.
fn panel(p: &[u8]) -> bool {
    grey(p).is_some_and(|v| v <= 62)
}

/// A lighter grey pixel of the text and icon (or the soft edge of a letter).
fn text(p: &[u8]) -> bool {
    grey(p).is_some_and(|v| v > 62)
}

/// True when `rgba` (w×h, 16:9) shows the console's notification panel at
/// the top centre.
pub fn visible(rgba: &[u8], w: usize, h: usize) -> bool {
    if w < 320 || h < 180 || rgba.len() < w * h * 4 {
        return false;
    }
    let px = |x: usize, y: usize| &rgba[(y * w + x) * 4..(y * w + x) * 4 + 4];
    let cx = w / 2;
    // The middle of the panel: ±5% of the width around the centre. The text
    // is longer than that, so the band is all panel and text. The whole
    // panel is ~19% of the width (±9%).
    let half = w * 5 / 100;
    // How a row across the middle looks: mostly panel, some text, little else.
    let row = |y: usize| {
        let (mut pan, mut txt) = (0usize, 0usize);
        for x in cx - half..cx + half {
            let p = px(x, y);
            if panel(p) {
                pan += 1;
            } else if text(p) {
                txt += 1;
            }
        }
        (pan, txt, 2 * half)
    };
    let min_h = h * 30 / 1000; // the panel is ~5.5% of the picture tall
    let max_h = h * 85 / 1000;
    let top = h * 17 / 100;
    let mut y = 0;
    while y < top {
        // A run of panel rows…
        let start = y;
        let (mut pan, mut txt, mut all) = (0, 0, 0);
        while y < top + max_h {
            let (p, t, n) = row(y);
            if (p + t) * 100 < n * 85 {
                break;
            }
            pan += p;
            txt += t;
            all += n;
            y += 1;
        }
        let tall = y - start;
        // …the right height, with text on it, and wider than the band:
        // the panel carries on past both sides of it.
        if (min_h..=max_h).contains(&tall) && txt * 100 >= all * 2 && pan * 100 >= all * 50 {
            let mid = start + tall / 2;
            let wide = |dir: i32| {
                let reach = w * 3 / 100;
                let mut n = 0;
                for i in half..half + reach {
                    let x = (cx as i32 + dir * i as i32) as usize;
                    let p = px(x, mid);
                    if panel(p) || text(p) {
                        n += 1;
                    }
                }
                n * 100 >= reach * 70
            };
            if wide(-1) && wide(1) {
                return true;
            }
        }
        y = y.max(start + 1);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 1280;
    const H: usize = 720;

    fn frame(fill: [u8; 3]) -> Vec<u8> {
        let mut f = vec![0u8; W * H * 4];
        for p in f.chunks_mut(4) {
            p[..3].copy_from_slice(&fill);
            p[3] = 255;
        }
        f
    }

    fn rect(f: &mut [u8], x0: usize, y0: usize, x1: usize, y1: usize, c: [u8; 3]) {
        for y in y0..y1 {
            for x in x0..x1 {
                f[(y * W + x) * 4..(y * W + x) * 4 + 3].copy_from_slice(&c);
            }
        }
    }

    /// The panel as it looks on a 720p picture: ~240×42 at the top centre,
    /// grey 22–38 with a slight left-to-right fade, white letters on it.
    fn with_toast(mut f: Vec<u8>, top: usize) -> Vec<u8> {
        let (x0, x1) = (520, 760);
        for x in x0..x1 {
            let g = (38 - (x - x0) * 16 / (x1 - x0)) as u8;
            rect(&mut f, x, top, x + 1, top + 42, [g, g, g.saturating_add(3)]);
        }
        rect(&mut f, 532, top + 12, 548, top + 30, [235, 235, 235]); // icon
        let mut x = 560;
        while x < 744 {
            rect(&mut f, x, top + 15, x + 3, top + 27, [240, 240, 240]); // letters
            x += 8;
        }
        f
    }

    #[test]
    fn finds_the_remote_play_notification() {
        // On a black band at the top, and over a bright game picture.
        assert!(visible(&with_toast(frame([0, 0, 0]), 39), W, H));
        assert!(visible(&with_toast(frame([140, 110, 90]), 20), W, H));
        assert!(visible(&with_toast(frame([60, 120, 40]), 60), W, H));
    }

    #[test]
    fn ignores_pictures_without_it() {
        assert!(!visible(&frame([0, 0, 0]), W, H));
        assert!(!visible(&frame([30, 30, 30]), W, H)); // dark grey, no text
        assert!(!visible(&frame([235, 235, 235]), W, H));
        // A dark grey box with text, but in the middle of the picture.
        let mut f = frame([0, 0, 0]);
        let t = with_toast(frame([0, 0, 0]), 39);
        f[W * 4 * 300..W * 4 * 342].copy_from_slice(&t[W * 4 * 39..W * 4 * 81]);
        assert!(!visible(&f, W, H));
        // A thin dark bar across the top with a white line: too short.
        let mut f = frame([100, 100, 100]);
        rect(&mut f, 0, 0, W, 12, [30, 30, 30]);
        rect(&mut f, 0, 5, W, 7, [240, 240, 240]);
        assert!(!visible(&f, W, H));
    }
}

#[cfg(test)]
mod real_pictures {
    /// CONSOLECAST_TOAST_DIR holds 1280×720 RGBA pictures named yes_*.rgba
    /// (with the notification) and no_*.rgba (without).
    #[test]
    #[ignore]
    fn real_screenshots() {
        let dir = std::env::var("CONSOLECAST_TOAST_DIR").expect("CONSOLECAST_TOAST_DIR");
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            let want = name.starts_with("yes_");
            let got = super::visible(&std::fs::read(&p).unwrap(), 1280, 720);
            println!("{name}: {got}");
            assert_eq!(got, want, "{name}");
        }
    }
}
