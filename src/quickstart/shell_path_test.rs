use std::ffi::OsString;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

#[test]
fn detects_shell_and_rc_file_for_zsh_bash_fish_and_fallback() {
    let home = tempfile::tempdir().unwrap();

    let zsh = detect_for(home.path(), Some("/bin/zsh"), true);
    assert_eq!(zsh.shell, Shell::Zsh);
    assert_eq!(zsh.rc_file, home.path().join(".zshrc"));
    assert_eq!(
        zsh.rc_line(),
        "export PATH=\"$HOME/.agentscm/bin:$PATH\" # agentscm"
    );
    assert_eq!(
        zsh.immediate_command(),
        "export PATH=\"$HOME/.agentscm/bin:$PATH\""
    );

    assert_eq!(zsh.source_command("~/.zshrc"), "source ~/.zshrc");

    let fish = detect_for(home.path(), Some("/opt/homebrew/bin/fish"), true);
    assert_eq!(fish.shell, Shell::Fish);
    assert_eq!(fish.rc_file, home.path().join(".config/fish/config.fish"));
    assert_eq!(
        fish.rc_line(),
        "fish_add_path -p \"$HOME/.agentscm/bin\" # agentscm"
    );
    assert_eq!(
        fish.immediate_command(),
        "fish_add_path -p \"$HOME/.agentscm/bin\""
    );
    assert_eq!(
        fish.source_command("~/.config/fish/config.fish"),
        "source ~/.config/fish/config.fish"
    );

    // Fallback for unknown or unset SHELL
    for shell in [None, Some(""), Some("/bin/sh"), Some("/bin/dash")] {
        let fallback = detect_for(home.path(), shell, false);
        assert_eq!(fallback.shell, Shell::Posix, "{shell:?}");
        assert_eq!(fallback.rc_file, home.path().join(".profile"), "{shell:?}");
        assert_eq!(fallback.source_command("~/.profile"), ". ~/.profile");
    }

    // Bash on Linux defaults to ~/.bashrc, falls back to ~/.bash_profile if only it exists.
    let bash_linux = detect_for(home.path(), Some("/usr/bin/bash"), false);
    assert_eq!(bash_linux.shell, Shell::Bash);
    assert_eq!(bash_linux.rc_file, home.path().join(".bashrc"));

    std::fs::write(home.path().join(".bash_profile"), "# profile\n").unwrap();
    let bash_linux_profile = detect_for(home.path(), Some("/bin/bash"), false);
    assert_eq!(
        bash_linux_profile.rc_file,
        home.path().join(".bash_profile")
    );

    // Bash on macOS defaults to ~/.bash_profile, falls back to ~/.bashrc if only it exists.
    let bash_macos = detect_for(home.path(), Some("/bin/bash"), true);
    assert_eq!(bash_macos.rc_file, home.path().join(".bash_profile"));

    std::fs::remove_file(home.path().join(".bash_profile")).unwrap();
    std::fs::write(home.path().join(".bashrc"), "# rc\n").unwrap();
    let bash_macos_rc = detect_for(home.path(), Some("/bin/bash"), true);
    assert_eq!(bash_macos_rc.rc_file, home.path().join(".bashrc"));
}

#[test]
fn detects_when_bin_dir_is_already_on_path() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join(".agentscm/bin");
    std::fs::create_dir_all(&bin).unwrap();

    assert!(!is_on_path(&bin, None));
    assert!(!is_on_path(&bin, Some(OsStr::new("/usr/bin:/bin"))));

    let exact = OsString::from(format!("/usr/bin:{}:/bin", bin.display()));
    assert!(is_on_path(&bin, Some(&exact)));

    let trailing = OsString::from(format!("{}/:/usr/bin", bin.display()));
    assert!(is_on_path(&bin, Some(&trailing)));

    let alias = home.path().join("bin-link");
    symlink(&bin, &alias).unwrap();
    let via_symlink = OsString::from(format!("/usr/bin:{}", alias.display()));
    assert!(is_on_path(&bin, Some(&via_symlink)));
}

#[test]
fn add_to_rc_is_idempotent_and_creates_parent_dirs_for_fish() {
    let home = tempfile::tempdir().unwrap();
    let target = detect_for(home.path(), Some("/usr/bin/fish"), false);
    assert!(!target.rc_file.exists());

    assert!(add_to_rc(&target).unwrap());
    let content = std::fs::read_to_string(&target.rc_file).unwrap();
    assert_eq!(
        content,
        "fish_add_path -p \"$HOME/.agentscm/bin\" # agentscm\n"
    );

    // Second call is a no-op and never duplicates.
    assert!(!add_to_rc(&target).unwrap());
    assert_eq!(std::fs::read_to_string(&target.rc_file).unwrap(), content);
}

#[test]
fn add_to_rc_respects_existing_lines_comments_permissions_and_symlinks() {
    let home = tempfile::tempdir().unwrap();
    let real_rc = home.path().join("dotfiles-zshrc");
    std::fs::write(
        &real_rc,
        "# export PATH=\"$HOME/.agentscm/bin:$PATH\"\nalias ll='ls -la'",
    )
    .unwrap();
    std::fs::set_permissions(&real_rc, std::fs::Permissions::from_mode(0o600)).unwrap();
    let rc_link = home.path().join(".zshrc");
    symlink(&real_rc, &rc_link).unwrap();

    let target = ShellTarget {
        shell: Shell::Zsh,
        rc_file: rc_link.clone(),
    };
    assert!(add_to_rc(&target).unwrap());

    // Symlink is preserved, target has the appended line on a fresh line and same permissions.
    assert!(rc_link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(
        real_rc.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let after = std::fs::read_to_string(&real_rc).unwrap();
    assert_eq!(
        after,
        "# export PATH=\"$HOME/.agentscm/bin:$PATH\"\nalias ll='ls -la'\nexport PATH=\"$HOME/.agentscm/bin:$PATH\" # agentscm\n"
    );

    // Manual entry without marker is respected and not duplicated.
    let manual_rc = home.path().join(".bashrc");
    std::fs::write(&manual_rc, "export PATH=\"$HOME/.agentscm/bin:$PATH\"\n").unwrap();
    let bash = ShellTarget {
        shell: Shell::Bash,
        rc_file: manual_rc.clone(),
    };
    assert!(!add_to_rc(&bash).unwrap());
}

#[test]
fn remove_from_rc_removes_only_marked_lines_and_preserves_rest_and_permissions() {
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join(".missing");
    assert!(!remove_from_rc(&missing).unwrap());

    let rc = home.path().join(".zshrc");
    let initial = concat!(
        "# user config\n",
        "export EDITOR=vim\n",
        "\n",
        "export PATH=\"$HOME/.agentscm/bin:$PATH\" # agentscm\n",
        "export PATH=\"$HOME/.local/bin:$PATH\"\n",
    );
    std::fs::write(&rc, initial).unwrap();
    std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o640)).unwrap();

    assert!(remove_from_rc(&rc).unwrap());
    assert_eq!(rc.metadata().unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(
        std::fs::read_to_string(&rc).unwrap(),
        concat!(
            "# user config\n",
            "export EDITOR=vim\n",
            "\n",
            "export PATH=\"$HOME/.local/bin:$PATH\"\n",
        )
    );
    // Second removal is a no-op.
    assert!(!remove_from_rc(&rc).unwrap());

    // Unmarked manual line is never removed.
    let manual = home.path().join(".bashrc");
    std::fs::write(&manual, "export PATH=\"$HOME/.agentscm/bin:$PATH\"\n").unwrap();
    assert!(!remove_from_rc(&manual).unwrap());
    assert_eq!(
        std::fs::read_to_string(&manual).unwrap(),
        "export PATH=\"$HOME/.agentscm/bin:$PATH\"\n"
    );

    // Explicitly read-only rc file is not silently replaced via rename.
    let ro = home.path().join(".readonly-zshrc");
    std::fs::write(&ro, "export EDITOR=vim\n").unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
    let ro_target = ShellTarget {
        shell: Shell::Zsh,
        rc_file: ro.clone(),
    };
    assert!(add_to_rc(&ro_target).is_err());
    assert_eq!(std::fs::read_to_string(&ro).unwrap(), "export EDITOR=vim\n");
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o644)).unwrap();
}
