//! PipeWire "split" devices: the virtual sinks and sources PipeWire makes from some channels of
//! a sound card (e.g. "Line1" from outputs 1 and 2 of an audio interface). They pass the audio
//! through a loopback to the card's hardware node, which adapts its rate for a few seconds after
//! a stream starts: playback and recording then run up to a few per mille apart, which breaks
//! measurements. Streams on a split device are opened on its hardware node instead, and only
//! use the split device's channels of it.

// without PipeWire, only `query` is used, which finds nothing
#![cfg_attr(
    not(all(
        feature = "cpal-pipewire",
        any(
            target_os = "linux",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "netbsd"
        )
    )),
    allow(dead_code)
)]

use std::collections::HashMap;

/// A split device: its hardware node, and which channel of it each of its channels is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Split {
    /// `node.name` of the hardware node.
    pub hw_node: String,
    /// The hardware node's channel count.
    pub hw_channels: u16,
    /// For each channel of the split device, its channel on the hardware node.
    pub channels: Vec<usize>,
}

impl Split {
    /// From the properties of a node, if it is a split device: `api.alsa.split.name` names the
    /// hardware node, `api.alsa.split.position` lists the hardware positions of its channels
    /// and `api.alsa.split.hw-position` those of the hardware node.
    pub fn from_props<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
        let hw_node = get("api.alsa.split.name")?.trim();
        let positions = parse_positions(get("api.alsa.split.position")?);
        let hw_positions = parse_positions(get("api.alsa.split.hw-position")?);
        if hw_node.is_empty() || positions.is_empty() {
            return None;
        }
        let channels = positions
            .iter()
            .map(|position| hw_positions.iter().position(|hw| hw == position))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            hw_node: hw_node.to_string(),
            hw_channels: u16::try_from(hw_positions.len()).ok()?,
            channels,
        })
    }
}

/// The split devices and the defaults, as PipeWire reported them.
#[derive(Debug, Default)]
pub(crate) struct Graph {
    /// By `node.name` of the split device.
    pub splits: HashMap<String, Split>,
    /// `node.name` of the default sink and source.
    pub default_sink: Option<String>,
    pub default_source: Option<String>,
}

impl Graph {
    /// The split device a cpal device id stands for, if it is one. cpal's ids are node names,
    /// except for the defaults.
    pub fn split(&self, id: &str) -> Option<&Split> {
        let name = match id {
            "sink_default" | "output_default" => self.default_sink.as_deref()?,
            "input_default" => self.default_source.as_deref()?,
            name => name,
        };
        self.splits.get(name)
    }
}

/// `[AUX0,AUX1]` or `[ FL, FR ]` as a list.
fn parse_positions(list: &str) -> Vec<String> {
    list.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split([',', ' '])
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// The node name in a default device's metadata value, `{ "name": "alsa_output.…" }`.
fn parse_default_name(value: &str) -> Option<String> {
    let after_key = &value[value.find("\"name\"")? + "\"name\"".len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();
    let rest = after_colon.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

/// Asks PipeWire for the split devices and the defaults. `None` if it can't be reached in time.
#[cfg(all(
    feature = "cpal-pipewire",
    any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd"
    )
))]
pub(crate) fn query() -> Option<Graph> {
    use std::{cell::RefCell, rc::Rc, time::Duration};

    use pipewire::{
        context::ContextRc, core::PW_ID_CORE, main_loop::MainLoopRc, metadata::Metadata,
        node::Node, types::ObjectType,
    };

    /// Initializes libpipewire for as long as it lives. `pw_init` and `pw_deinit` count, so
    /// this works alongside cpal's own.
    struct Init;
    impl Init {
        fn new() -> Self {
            unsafe { pipewire::sys::pw_init(std::ptr::null_mut(), std::ptr::null_mut()) };
            Self
        }
    }
    impl Drop for Init {
        fn drop(&mut self) {
            unsafe { pipewire::sys::pw_deinit() };
        }
    }

    // declared first, so it is dropped after every PipeWire object
    let _init = Init::new();
    let mainloop = MainLoopRc::new(None).ok()?;
    let context = ContextRc::new(&mainloop, None).ok()?;
    let core = context.connect_rc(None).ok()?;
    let registry = core.get_registry_rc().ok()?;

    let graph = Rc::new(RefCell::new(Graph::default()));
    // the proxies and listeners must live until the answers are in
    let nodes: Rc<RefCell<Vec<(Node, pipewire::node::NodeListener)>>> = Rc::default();
    let metadata: Rc<RefCell<Vec<(Metadata, pipewire::metadata::MetadataListener)>>> =
        Rc::default();
    // the syncs still to be answered: once none is left, everything has been reported
    let pending = Rc::new(RefCell::new(vec![core.sync(0).ok()?]));

    let _core_listener = core
        .add_listener_local()
        .done({
            let pending = pending.clone();
            let mainloop = mainloop.clone();
            move |id, seq| {
                if id != PW_ID_CORE {
                    return;
                }
                let mut pending = pending.borrow_mut();
                pending.retain(|s| *s != seq);
                if pending.is_empty() {
                    mainloop.quit();
                }
            }
        })
        .register();

    let _registry_listener = registry
        .add_listener_local()
        .global({
            let registry = registry.clone();
            let core = core.clone();
            let graph = graph.clone();
            let pending = pending.clone();
            move |global| {
                let Some(props) = global.props else {
                    return;
                };
                match global.type_ {
                    ObjectType::Node => {
                        // only the sinks and sources can be split devices
                        if !props
                            .get("media.class")
                            .is_some_and(|c| c == "Audio/Sink" || c == "Audio/Source")
                        {
                            return;
                        }
                        let Ok(node) = registry.bind::<Node, _>(global) else {
                            return;
                        };
                        let graph = graph.clone();
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                let Some(props) = info.props() else {
                                    return;
                                };
                                let Some(name) = props.get("node.name") else {
                                    return;
                                };
                                if let Some(split) = Split::from_props(|key| props.get(key)) {
                                    graph.borrow_mut().splits.insert(name.to_string(), split);
                                }
                            })
                            .register();
                        nodes.borrow_mut().push((node, listener));
                    }
                    ObjectType::Metadata => {
                        if props.get("metadata.name") != Some("default") {
                            return;
                        }
                        let Ok(meta) = registry.bind::<Metadata, _>(global) else {
                            return;
                        };
                        let graph = graph.clone();
                        let listener = meta
                            .add_listener_local()
                            .property(move |_, key, _, value| {
                                let name = value.and_then(parse_default_name);
                                match key {
                                    Some("default.audio.sink") => {
                                        graph.borrow_mut().default_sink = name;
                                    }
                                    Some("default.audio.source") => {
                                        graph.borrow_mut().default_source = name;
                                    }
                                    _ => {}
                                }
                                0
                            })
                            .register();
                        metadata.borrow_mut().push((meta, listener));
                    }
                    _ => return,
                }
                // the bound object's info arrives before the answer to this sync
                if let Ok(seq) = core.sync(0) {
                    pending.borrow_mut().push(seq);
                }
            }
        })
        .register();

    // never block a stream from starting for long
    let timed_out = Rc::new(RefCell::new(false));
    let timer = mainloop.loop_().add_timer({
        let mainloop = mainloop.clone();
        let timed_out = timed_out.clone();
        move |_| {
            *timed_out.borrow_mut() = true;
            mainloop.quit();
        }
    });
    let _ = timer.update_timer(Some(Duration::from_secs(1)), None);
    mainloop.run();

    if *timed_out.borrow() {
        return None;
    }
    let graph = graph.take();
    Some(graph)
}

/// Without PipeWire there are no split devices.
#[cfg(not(all(
    feature = "cpal-pipewire",
    any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd"
    )
)))]
pub(crate) fn query() -> Option<Graph> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a str> {
        move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    #[test]
    fn a_split_device_maps_its_channels_to_the_hardware_node() {
        // the second stereo output of a four-channel interface
        let line2 = [
            ("api.alsa.split.name", "alsa_output.hw_M4_0"),
            ("api.alsa.split.position", "[AUX2,AUX3]"),
            ("api.alsa.split.hw-position", "[AUX0,AUX1,AUX2,AUX3]"),
            ("audio.position", "[ FL, FR ]"),
        ];
        assert_eq!(
            Split::from_props(props(&line2)),
            Some(Split {
                hw_node: "alsa_output.hw_M4_0".into(),
                hw_channels: 4,
                channels: vec![2, 3],
            })
        );
        let mic = [
            ("api.alsa.split.name", "alsa_input.hw_M4_0"),
            ("api.alsa.split.position", "[ AUX0 ]"),
            ("api.alsa.split.hw-position", "[ AUX0, AUX1, AUX2, AUX3 ]"),
        ];
        assert_eq!(Split::from_props(props(&mic)).unwrap().channels, [0]);
    }

    #[test]
    fn other_nodes_are_no_split_devices() {
        // a plain sound card
        assert_eq!(
            Split::from_props(props(&[("audio.position", "[ FL, FR ]")])),
            None
        );
        // a position the hardware node doesn't have
        let broken = [
            ("api.alsa.split.name", "alsa_output.hw_M4_0"),
            ("api.alsa.split.position", "[AUX4]"),
            ("api.alsa.split.hw-position", "[AUX0,AUX1,AUX2,AUX3]"),
        ];
        assert_eq!(Split::from_props(props(&broken)), None);
    }

    #[test]
    fn defaults_resolve_to_their_node() {
        let split = |hw: &str| Split {
            hw_node: hw.into(),
            hw_channels: 4,
            channels: vec![0],
        };
        let graph = Graph {
            splits: HashMap::from([
                ("line1".to_string(), split("hw_out")),
                ("mic1".to_string(), split("hw_in")),
            ]),
            default_sink: Some("line1".into()),
            default_source: Some("mic1".into()),
        };
        assert_eq!(graph.split("line1").unwrap().hw_node, "hw_out");
        assert_eq!(graph.split("sink_default").unwrap().hw_node, "hw_out");
        assert_eq!(graph.split("output_default").unwrap().hw_node, "hw_out");
        assert_eq!(graph.split("input_default").unwrap().hw_node, "hw_in");
        assert_eq!(graph.split("alsa_output.pci-0000_00_1f.3"), None);
        assert_eq!(Graph::default().split("sink_default"), None);
    }

    #[test]
    fn default_metadata_names_a_node() {
        assert_eq!(
            parse_default_name(r#"{"name":"alsa_output.usb-MOTU_M4.HiFi__Line1__sink"}"#)
                .as_deref(),
            Some("alsa_output.usb-MOTU_M4.HiFi__Line1__sink")
        );
        assert_eq!(
            parse_default_name(r#"{ "name": "mic" }"#).as_deref(),
            Some("mic")
        );
        assert_eq!(parse_default_name("{}"), None);
    }
}
