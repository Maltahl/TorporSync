//! ui/ui.css `:root` holds exactly the design tokens (ux-juxtaposed.md "Tokens"; the site's theme.css and the addon's Theme.lua hold the same values).
#[test]
fn css_root_holds_the_token_table() {
    let css = include_str!("../ui/ui.css");
    let root = &css[css.find(":root{").expect(":root block")..];
    let root = &root[..root.find('}').unwrap()];
    for (name, hex) in [
        ("--bg", "#0D0E12"), ("--card", "#181A20"), ("--card2", "#20232B"), ("--line", "#3A2E20"), ("--fg", "#E2E4E9"), ("--mut", "#9AA0AD"),
        ("--gold", "#F0B938"), ("--focus", "#F0B938"), ("--aggro", "#D92B2B"), ("--good", "#4CC26A"), ("--blue", "#3FA7FF"), ("--warn", "#FF9F1C"),
    ] {
        let at = root.find(&format!("{name}:")).unwrap_or_else(|| panic!("{name} missing"));
        let val = root[at + name.len() + 1..].split([';', '\n']).next().unwrap();
        assert!(val.eq_ignore_ascii_case(hex), "{name} is {val}, the token table says {hex}");
    }
    assert!(css.contains("wowsim-torpor site/guild/theme.css"), "names its source");
    assert!(root.contains("--font-mono:\"TorporMono\""));
}
