mod extension_ecosystem_common;

use extension_ecosystem_common::{
    empty_provider, make_workspace, session_with_provider, test_config, write_script,
};

const EPHEMERAL_SCRIPT: &str = r#"
loom.register_command{
  name = "eph_set",
  description = "Set an ephemeral value",
  execute = function(args, ctx)
    loom.ephemeral.set("token", args)
    return tostring(loom.ephemeral.get("token"))
  end,
}
loom.register_command{
  name = "eph_get",
  description = "Read an ephemeral value",
  execute = function(args, ctx)
    local value = loom.ephemeral.get("token")
    if value == nil then return "nil" end
    return tostring(value)
  end,
}
"#;

#[tokio::test]
async fn ephemeral_values_survive_same_generation_and_clear_on_reload() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "ephemeral.lua", EPHEMERAL_SCRIPT);
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());
    assert_eq!(session.run_command("eph_set", "v1").await.unwrap(), "v1");
    assert_eq!(session.run_command("eph_get", "").await.unwrap(), "v1");

    write_script(
        &workspace,
        "ephemeral.lua",
        &format!("{EPHEMERAL_SCRIPT}\n-- generation marker\n"),
    );
    assert!(session.reload_extensions());
    assert_eq!(session.run_command("eph_get", "").await.unwrap(), "nil");
    assert_eq!(session.run_command("eph_set", "v2").await.unwrap(), "v2");
    assert_eq!(session.run_command("eph_get", "").await.unwrap(), "v2");
    assert!(session.take_extension_errors().is_empty());
}
