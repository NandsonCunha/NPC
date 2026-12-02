//! Lista o microfone e o alto-falante que a voz vai usar (não grava nada).
//! `cargo run -p npc-client --example audio_devices`
use cpal::traits::{DeviceTrait, HostTrait};

fn main() {
    let host = cpal::default_host();
    println!("Sistema de áudio: {:?}", host.id());
    for (what, dev) in [("Microfone", host.default_input_device()), ("Alto-falante", host.default_output_device())] {
        match dev {
            Some(d) => {
                let name = d.description().map(|x| x.to_string()).unwrap_or_else(|_| "?".into());
                let cfg = if what == "Microfone" { d.default_input_config() } else { d.default_output_config() };
                println!("{what}: {name} — {cfg:?}");
            }
            None => println!("{what}: nenhum encontrado"),
        }
    }
}
