use std::collections::HashMap;
use std::sync::OnceLock;

fn table() -> &'static HashMap<String, usize> {
    static TABLE: OnceLock<HashMap<String, usize>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let Some(path) = std::env::var_os("VAEL_GAME_NATIVES") else {
            return HashMap::new();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let table = parse(&text);
                tracing::info!(path = %std::path::Path::new(&path).display(), names = table.len(), "game natives loaded");
                table
            }
            Err(e) => {
                tracing::warn!(path = %std::path::Path::new(&path).display(), error = %e, "game natives not read");
                HashMap::new()
            }
        }
    })
}

fn is_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_uppercase()) && text.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

pub(crate) fn parse(text: &str) -> HashMap<String, usize> {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let name = cols.next()?.trim();
            let rva = cols.next()?.trim();
            let rva = usize::from_str_radix(rva.strip_prefix("0x")?, 16).ok()?;
            (is_name(name) && rva != 0).then(|| (name.to_owned(), rva))
        })
        .collect()
}

pub(crate) fn inside(rva: usize, image: (usize, usize)) -> Option<usize> {
    (rva < image.1).then(|| image.0.checked_add(rva)).flatten()
}

pub(crate) fn address(name: &str) -> Option<usize> {
    let rva = *table().get(name)?;
    inside(rva, super::fields::title_image()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_line_is_a_name_and_a_hex_rva() {
        let t = parse("CREATE_VEHICLE\t0x1a2b\nbad line\nEMPTY\t0x0\n");
        assert_eq!(t.get("CREATE_VEHICLE"), Some(&0x1a2b));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn natives_tsv_reads_only_named_rows_with_the_0x_prefix() {
        let text = "5120\t0x221c1f0\t0x7ff6a0001000\t0x0\t0x10\n\
                    REQUEST_MODEL\t0x5a75ca0\t0x1\n\
                    HAS_MODEL_LOADED\t5a75d10\n\
                    SET_PLAYER_MODEL\t0X44d2c10\n\
                    request_model\t0x10\n\
                    CREATE_VEHICLE\t0x44d2c10\n";
        let t = parse(text);
        assert_eq!(t.get("REQUEST_MODEL"), Some(&0x5a7_5ca0));
        assert_eq!(t.get("CREATE_VEHICLE"), Some(&0x44d_2c10));
        assert_eq!(t.len(), 2);
        assert!(!t.contains_key("5120"));
        assert!(!t.contains_key("HAS_MODEL_LOADED"));
    }

    #[test]
    fn an_address_outside_the_title_image_is_never_called() {
        let image = (0x1_4000_0000usize, 0x800_0000usize);
        assert_eq!(inside(0x5a7_5ca0, image), Some(0x1_45a7_5ca0));
        assert_eq!(inside(0x800_0000, image), None);
        assert_eq!(inside(0x7ff6_a000_1000, image), None);
    }
}
