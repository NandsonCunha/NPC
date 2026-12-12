//! Menções (`@Nome`) nas mensagens.
//!
//! No texto que vai para o host a menção é `<@id>` (o nome pode repetir ou mudar; o id não).
//! O app troca para `@Nome` ao mostrar e de volta para `<@id>` ao enviar.

/// Troca `@Nome` por `<@id>`, para os nomes de `members` (`(id, nome)`). Nomes mais longos
/// primeiro ("@Ana Clara" ganha de "@Ana"); maiúsculas e minúsculas tanto faz.
pub fn encode(text: &str, members: &[(i64, &str)]) -> String {
    let mut list: Vec<(i64, Vec<char>)> =
        members.iter().filter(|(_, n)| !n.trim().is_empty()).map(|(id, n)| (*id, n.chars().collect())).collect();
    list.sort_by_key(|(_, n)| std::cmp::Reverse(n.len()));
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        // "@" no começo ou depois de algo que não é letra/número (e-mails não viram menção)
        if chars[i] == '@' && (i == 0 || !chars[i - 1].is_alphanumeric()) {
            let rest = &chars[i + 1..];
            let found = list.iter().find(|(_, n)| {
                rest.len() >= n.len()
                    && rest[..n.len()].iter().zip(n).all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
                    && rest.get(n.len()).is_none_or(|c| !c.is_alphanumeric())
            });
            if let Some((id, n)) = found {
                out.push_str(&format!("<@{id}>"));
                i += 1 + n.len();
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Pedaços do texto: texto normal ou menção (id).
fn parts(text: &str) -> Vec<Result<&str, i64>> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(start) = rest.find("<@") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('>') else { break };
        match after[..end].parse::<i64>() {
            Ok(id) if end <= 20 => {
                out.push(Ok(&rest[..start]));
                out.push(Err(id));
                rest = &after[end + 1..];
            }
            _ => {
                out.push(Ok(&rest[..start + 2]));
                rest = after;
            }
        }
    }
    out.push(Ok(rest));
    out
}

/// Troca `<@id>` por `@Nome` (`name_of` devolve o nome; `None` = "@alguém").
pub fn decode(text: &str, name_of: impl Fn(i64) -> Option<String>) -> String {
    parts(text)
        .into_iter()
        .map(|p| match p {
            Ok(s) => s.to_string(),
            Err(id) => format!("@{}", name_of(id).unwrap_or_else(|| "alguém".into())),
        })
        .collect()
}

/// A mensagem menciona essa pessoa?
pub fn mentions(text: &str, id: i64) -> bool {
    parts(text).into_iter().any(|p| p == Err(id))
}

/// Se o texto termina com uma menção sendo digitada ("oi @an"), devolve o que vem depois do "@".
pub fn typing(text: &str) -> Option<&str> {
    let at = text.rfind('@')?;
    let before = text[..at].chars().next_back();
    let query = &text[at + 1..];
    // Até duas palavras ("@Ana Cl"), sem passar disso
    let ok = before.is_none_or(|c| !c.is_alphanumeric())
        && query.chars().count() <= 32
        && query.split(' ').count() <= 2
        && !query.starts_with(' ');
    ok.then_some(query)
}

/// Completa a menção sendo digitada com o nome escolhido.
pub fn complete(text: &str, name: &str) -> String {
    match text.rfind('@') {
        Some(at) => format!("{}@{name} ", &text[..at]),
        None => format!("{text}@{name} "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: &[(i64, &str)] = &[(1, "Ana"), (2, "Ana Clara"), (3, "Lucas")];

    #[test]
    fn codifica_e_mostra_mencoes() {
        let enc = encode("oi @ana clara e @Lucas, cadê a @Ana?", M);
        assert_eq!(enc, "oi <@2> e <@3>, cadê a <@1>?");
        assert!(mentions(&enc, 3));
        assert!(!mentions(&enc, 4));
        let name = |id| M.iter().find(|(i, _)| *i == id).map(|(_, n)| n.to_string());
        assert_eq!(decode(&enc, name), "oi @Ana Clara e @Lucas, cadê a @Ana?");
        assert_eq!(decode("<@9> oi", |_| None), "@alguém oi");
    }

    #[test]
    fn nao_confunde_com_outras_coisas() {
        assert_eq!(encode("mail ana@ana.com e @Anabela", M), "mail ana@ana.com e @Anabela");
        assert_eq!(decode("a <@x> b <@ c", |_| None), "a <@x> b <@ c");
        assert!(!mentions("<@12", 12));
    }

    #[test]
    fn mencao_sendo_digitada() {
        assert_eq!(typing("oi @an"), Some("an"));
        assert_eq!(typing("@"), Some(""));
        assert_eq!(typing("oi @Ana Cl"), Some("Ana Cl"));
        assert_eq!(typing("mail a@b"), None);
        assert_eq!(typing("@Ana Clara tudo bem"), None);
        assert_eq!(complete("oi @an", "Ana Clara"), "oi @Ana Clara ");
    }
}
