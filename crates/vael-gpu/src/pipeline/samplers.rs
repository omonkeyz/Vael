use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

const FILE: &str = "static-samplers.txt";
const MAX: usize = 1024;
const CHUNK: usize = 1;

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_SAMPLER_ORDER").is_none_or(|v| v != "0"))
}

pub(crate) fn key(s: &D3D12_STATIC_SAMPLER_DESC) -> String {
    format!(
        "{:x} {:x} {:x} {:x} {:08x} {:x} {:x} {:x} {:08x} {:08x} {:x}",
        s.Filter.0,
        s.AddressU.0,
        s.AddressV.0,
        s.AddressW.0,
        s.MipLODBias.to_bits(),
        s.MaxAnisotropy,
        s.ComparisonFunc.0,
        s.BorderColor.0,
        s.MinLOD.to_bits(),
        s.MaxLOD.to_bits(),
        s.ShaderVisibility.0
    )
}

pub(crate) fn desc(key: &str, register: u32) -> Option<D3D12_STATIC_SAMPLER_DESC> {
    let w: Vec<u32> = key.split(' ').map(|p| u32::from_str_radix(p, 16)).collect::<Result<_, _>>().ok()?;
    let [filter, u, v, w_, bias, aniso, cmp, border, min, max, vis] = w[..] else {
        return None;
    };
    Some(D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER(filter as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(u as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(v as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(w_ as i32),
        MipLODBias: f32::from_bits(bias),
        MaxAnisotropy: aniso,
        ComparisonFunc: D3D12_COMPARISON_FUNC(cmp as i32),
        BorderColor: D3D12_STATIC_BORDER_COLOR(border as i32),
        MinLOD: f32::from_bits(min),
        MaxLOD: f32::from_bits(max),
        ShaderRegister: register,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY(vis as i32),
    })
}

#[derive(Default)]
pub(crate) struct Order {
    list: Vec<String>,
    at: HashMap<String, usize>,
    made: usize,
    prefix: Vec<String>,
    changed: bool,
}

impl Order {
    pub(crate) fn from_lines(text: &str) -> Order {
        let mut order = Order::default();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if order.list.len() >= MAX {
                break;
            }
            if desc(line, 0).is_some() && !order.at.contains_key(line) {
                order.push(line.to_owned());
            }
        }
        order.changed = false;
        order
    }

    fn push(&mut self, key: String) {
        let mut h = blake3::Hasher::new();
        if let Some(last) = self.prefix.last() {
            h.update(last.as_bytes());
        }
        h.update(key.as_bytes());
        self.prefix.push(h.finalize().to_hex()[..16].to_owned());
        self.at.insert(key.clone(), self.list.len());
        self.list.push(key);
        self.changed = true;
    }

    pub(crate) fn made(&mut self, n: usize) {
        self.made = n.min(self.list.len());
    }

    pub(crate) fn tag(&mut self, keys: &[String]) -> Option<String> {
        let mut last = 0;
        let mut all_made = true;
        for key in keys {
            match self.at.get(key) {
                Some(&i) if i < self.made => last = last.max(i + 1),
                Some(_) => all_made = false,
                None => {
                    all_made = false;
                    if self.list.len() < MAX {
                        self.push(key.clone());
                    }
                }
            }
        }
        (all_made && last > 0).then(|| format!(" static samplers {last} {}", self.prefix[last - 1]))
    }

    pub(crate) fn text(&self) -> String {
        self.list.join("\n")
    }
}

static ORDER: Mutex<Option<Order>> = Mutex::new(None);

struct Kept(#[allow(dead_code)] Vec<ID3D12RootSignature>);
unsafe impl Send for Kept {}
unsafe impl Sync for Kept {}
static KEPT: OnceLock<Kept> = OnceLock::new();

fn order() -> std::sync::MutexGuard<'static, Option<Order>> {
    let mut order = ORDER.lock().unwrap_or_else(|e| e.into_inner());
    if order.is_none() {
        let text = super::library::folder()
            .and_then(|d| std::fs::read_to_string(d.join(FILE)).ok())
            .unwrap_or_default();
        *order = Some(Order::from_lines(&text));
    }
    order
}

pub(crate) fn prewarm(device: &ID3D12Device) {
    if !on() || KEPT.get().is_some() || super::library::folder().is_none() {
        return;
    }
    let mut guard = order();
    let order = guard.get_or_insert_default();
    let mut kept = Vec::new();
    let mut made = 0;
    for chunk in order.list.chunks(CHUNK) {
        let descs: Option<Vec<D3D12_STATIC_SAMPLER_DESC>> =
            chunk.iter().enumerate().map(|(i, k)| desc(k, i as u32)).collect();
        let Some(descs) = descs else { break };
        match super::host::root_signature(device, &[], &descs, true) {
            Ok((root, _)) => {
                kept.push(root);
                made += descs.len();
            }
            Err(e) => {
                tracing::warn!(error = %e, made, "static samplers not all made ahead; the rest are not kept in the library");
                break;
            }
        }
    }
    order.made(made);
    let _ = KEPT.set(Kept(kept));
    tracing::info!(
        made,
        listed = order.list.len(),
        "static samplers made ahead in a fixed order: pipelines naming only these are kept in the pipeline library (VAEL_SAMPLER_ORDER=0: none with static samplers are)"
    );
}

pub(crate) fn tag(samplers: &[D3D12_STATIC_SAMPLER_DESC]) -> Option<String> {
    if samplers.is_empty() {
        return Some(String::new());
    }
    if !on() || KEPT.get().is_none() {
        return None;
    }
    let keys: Vec<String> = samplers.iter().map(key).collect();
    order().get_or_insert_default().tag(&keys)
}

pub(crate) fn changed() -> bool {
    ORDER.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|o| o.changed)
}

pub(crate) fn save(dir: &std::path::Path) -> std::io::Result<()> {
    let text = {
        let mut guard = ORDER.lock().unwrap_or_else(|e| e.into_inner());
        let Some(order) = guard.as_mut().filter(|o| o.changed) else {
            return Ok(());
        };
        order.changed = false;
        order.text()
    };
    super::library::write_atomically(&dir.join(FILE), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sampler(filter: D3D12_FILTER, bias: f32) -> D3D12_STATIC_SAMPLER_DESC {
        D3D12_STATIC_SAMPLER_DESC {
            Filter: filter,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_MIRROR,
            MipLODBias: bias,
            MaxAnisotropy: 4,
            ComparisonFunc: D3D12_COMPARISON_FUNC_LESS,
            BorderColor: D3D12_STATIC_BORDER_COLOR_OPAQUE_WHITE,
            MinLOD: 0.5,
            MaxLOD: 12.0,
            ShaderRegister: 7,
            RegisterSpace: 3,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        }
    }

    #[test]
    fn a_sampler_key_reads_back_as_the_same_sampler_at_any_register() {
        let s = sampler(D3D12_FILTER_MIN_MAG_MIP_LINEAR, -0.25);
        let k = key(&s);
        let back = desc(&k, 2).unwrap();
        assert_eq!(key(&back), k);
        assert_eq!(back.ShaderRegister, 2);
        assert_eq!(back.RegisterSpace, 0);
        let mut moved = s;
        moved.ShaderRegister = 0;
        moved.RegisterSpace = 9;
        assert_eq!(key(&moved), k);
        assert_ne!(key(&sampler(D3D12_FILTER_MIN_MAG_MIP_POINT, -0.25)), k);
        assert!(desc("1 2 3", 0).is_none());
        assert!(desc("zz 0 0 0 0 0 0 0 0 0 0", 0).is_none());
    }

    #[test]
    fn only_pipelines_whose_samplers_were_all_made_ahead_are_kept() {
        let a = key(&sampler(D3D12_FILTER_MIN_MAG_MIP_POINT, 0.0));
        let b = key(&sampler(D3D12_FILTER_MIN_MAG_MIP_LINEAR, 0.0));
        let c = key(&sampler(D3D12_FILTER_ANISOTROPIC, 0.0));
        let mut first = Order::from_lines("");
        first.made(0);
        assert_eq!(first.tag(&[a.clone(), b.clone()]), None);
        assert_eq!(first.tag(&[c.clone()]), None);
        assert!(first.changed);
        let listed = first.text();
        assert_eq!(listed.lines().collect::<Vec<_>>(), [&a[..], &b[..], &c[..]]);

        let mut next = Order::from_lines(&listed);
        assert!(!next.changed);
        next.made(2);
        let ab = next.tag(&[b.clone(), a.clone()]).unwrap();
        assert!(ab.starts_with(" static samplers 2 "));
        let only_a = next.tag(&[a.clone()]).unwrap();
        assert!(only_a.starts_with(" static samplers 1 "));
        assert_ne!(ab, only_a);
        assert_eq!(next.tag(&[a.clone(), c.clone()]), None, "c was listed but not made ahead");
        assert!(!next.changed);

        let mut other = Order::from_lines(&[b.clone(), a.clone(), c.clone()].join("\n"));
        other.made(3);
        assert_ne!(other.tag(&[a.clone(), b.clone()]), Some(ab.clone()), "another order never shares a name");
        let mut same = Order::from_lines(&listed);
        same.made(3);
        assert_eq!(same.tag(&[a, b]), Some(ab));
    }

    #[test]
    fn every_kind_of_listed_sampler_makes_a_root_signature_of_its_own() {
        let Some(host) = crate::host::host() else {
            return;
        };
        for vis in [
            D3D12_SHADER_VISIBILITY_ALL,
            D3D12_SHADER_VISIBILITY_VERTEX,
            D3D12_SHADER_VISIBILITY_PIXEL,
            D3D12_SHADER_VISIBILITY_MESH,
        ] {
            for (filter, cmp) in [
                (D3D12_FILTER_MIN_MAG_MIP_POINT, D3D12_COMPARISON_FUNC_NEVER),
                (D3D12_FILTER_ANISOTROPIC, D3D12_COMPARISON_FUNC_NEVER),
                (D3D12_FILTER_COMPARISON_MIN_MAG_LINEAR_MIP_POINT, D3D12_COMPARISON_FUNC_LESS_EQUAL),
            ] {
                let mut s = sampler(filter, 0.0);
                s.ComparisonFunc = cmp;
                s.ShaderVisibility = vis;
                let d = desc(&key(&s), 0).unwrap();
                assert!(
                    super::super::host::root_signature(&host.device, &[], &[d], true).is_ok(),
                    "visibility {} filter {}",
                    vis.0,
                    filter.0
                );
            }
        }
    }

    #[test]
    fn the_list_keeps_its_order_drops_repeats_and_bad_lines_and_stops_at_its_cap() {
        let a = key(&sampler(D3D12_FILTER_MIN_MAG_MIP_POINT, 0.0));
        let b = key(&sampler(D3D12_FILTER_MIN_MAG_MIP_LINEAR, 0.0));
        let text = format!("{b}\n\nnot a sampler\n{a}\n{b}\n");
        let order = Order::from_lines(&text);
        assert_eq!(order.text(), format!("{b}\n{a}"));
        let many: Vec<String> = (0..MAX + 10).map(|i| key(&sampler(D3D12_FILTER_MIN_MAG_MIP_POINT, i as f32))).collect();
        let mut full = Order::from_lines(&many.join("\n"));
        assert_eq!(full.list.len(), MAX);
        full.made(MAX);
        assert_eq!(full.tag(&[many[MAX + 5].clone()]), None);
        assert_eq!(full.list.len(), MAX);
        assert!(full.tag(&[many[MAX - 1].clone()]).is_some());
    }
}
