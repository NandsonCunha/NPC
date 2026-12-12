//! Diagnóstico da escolha de tela (P16): lista as telas e janelas que o NPC mostraria.
//! `cargo run -p npc-client --example list_sources` (o resumo dos descartes sai no terminal).

fn main() {
    // Não escreve no npc-erros.log de verdade
    unsafe { std::env::set_var("NPC_NO_ERROR_LOG", "1") };
    for s in npc_client::screen::list_sources() {
        let thumb = s.thumb.as_ref().map(|(w, h, _)| format!("{w}x{h}")).unwrap_or_else(|| "sem miniatura".into());
        println!("{:?}  {}  ({thumb})", s.source, s.name);
    }
}
