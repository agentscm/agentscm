use super::super::store::ForgeIdentity;
use super::*;

fn sample_user(disabled: bool) -> User {
    User {
        id: "usr_1".into(),
        identity: ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id: 1,
        },
        login: "alice".into(),
        name: None,
        disabled,
    }
}

#[test]
fn lifecycle_reader_who_resolves_token_and_checks_disabled_person() {
    let enabled = sample_user(false);
    let disabled = sample_user(true);
    let resolved = WorkLifecycleReader::Token("tok_1")
        .who(|token| {
            assert_eq!(token, "tok_1");
            Ok(WorkWho {
                token: "tok_1".into(),
                repository: "acme/widgets".into(),
                repository_id: Some(101),
                agent: "agent1".into(),
                read_only: true,
                owner: enabled.clone(),
            })
        })
        .unwrap();
    assert_eq!(resolved.token, "tok_1");
    assert_eq!(resolved.repository, "acme/widgets");
    assert_eq!(resolved.repository_id, Some(101));
    assert!(resolved.read_only);

    let person = WorkLifecycleReader::Person {
        owner: &enabled,
        repository: "acme/widgets",
        repository_id: 101,
    }
    .who(|_| unreachable!("person reader must not look up a token"))
    .unwrap();
    assert_eq!(person.owner.id, "usr_1");
    assert_eq!(person.repository, "acme/widgets");
    assert_eq!(person.repository_id, Some(101));
    assert!(!person.read_only);

    assert!(matches!(
        WorkLifecycleReader::Person {
            owner: &disabled,
            repository: "acme/widgets",
            repository_id: 101,
        }
        .who(|_| unreachable!("disabled person must fail before token lookup")),
        Err(HubError::Unauthorized)
    ));
}
