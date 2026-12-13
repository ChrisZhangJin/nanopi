use super::*;

#[test]
fn a_plugin_with_nothing_granted_says_so_rather_than_going_blank() {
    let g = PluginGrants {
        plugin_name: "p".into(),
        path: "/tmp/p.wasm".into(),
        grants: Vec::new(),
    };
    assert_eq!(g.summary(), "no grants");
}

#[test]
fn grants_render_in_the_order_they_were_baked() {
    let g = PluginGrants {
        plugin_name: "p".into(),
        path: "/tmp/p.wasm".into(),
        grants: vec!["allow_fs".into(), "allow_tools(find, read)".into()],
    };
    assert_eq!(g.summary(), "allow_fs, allow_tools(find, read)");
}
