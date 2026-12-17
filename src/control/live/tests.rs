use super::*;

#[test]
fn a_remote_agents_message_key_names_its_binding_never_a_block() {
    let b = BindingId(cs::new_id());
    let key = message_key(b);
    assert!(key.starts_with("binding:"));
    assert_eq!(binding_of_key(&key), Some(b));
    assert_eq!(binding_of_key("block:91"), None, "a pane's block is no binding");
}
