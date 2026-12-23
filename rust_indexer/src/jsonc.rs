// Work on bytes, preserving UTF-8 in strings and whitespace between tokens.
pub fn parse(raw: &str) -> Result<serde_json::Value, serde_json::Error> {
    let mut data = raw.trim_start_matches('\u{feff}').as_bytes().to_vec();
    let mut i = 0;
    let mut comma = None;
    while i < data.len() {
        match data[i] {
            b'"' => {
                comma = None;
                i += 1;
                while i < data.len() && data[i] != b'"' {
                    if data[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'/' if data.get(i + 1) == Some(&b'/') => {
                let start = i;
                while i < data.len() && !matches!(data[i], b'\r' | b'\n') {
                    i += 1;
                }
                data[start..i].fill(b' ');
                continue;
            }
            b'/' if data.get(i + 1) == Some(&b'*') => {
                let Some(close) = data[i + 2..].windows(2).position(|w| w == b"*/") else {
                    break;
                };
                let end = i + 4 + close;
                for byte in &mut data[i..end] {
                    if !matches!(*byte, b'\r' | b'\n') {
                        *byte = b' ';
                    }
                }
                i = end;
                continue;
            }
            b',' => comma = Some(i),
            b'}' | b']' => {
                if let Some(pos) = comma.take() {
                    data[pos] = b' ';
                }
            }
            b if b.is_ascii_whitespace() => (),
            _ => comma = None,
        }
        i += 1;
    }
    serde_json::from_slice(&data)
}
