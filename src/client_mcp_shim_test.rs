use super::*;

fn line(value: Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(&value).unwrap();
    line.push(b'\n');
    line
}

#[test]
fn a_new_server_gets_the_agents_initialize_and_held_calls_after_its_reply() {
    let mut session = Session::default();
    let initialize = line(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}));
    let initialized = line(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    assert_eq!(
        session.agent_line(initialize.clone()),
        Route::Server(vec![initialize.clone()])
    );
    let reply = line(json!({"jsonrpc":"2.0","id":0,"result":{"capabilities":{}}}));
    assert_eq!(
        session.server_line(reply.clone()),
        Route::Agent(vec![reply.clone()])
    );
    session.agent_line(initialized.clone());
    assert!(session.idle());

    assert_eq!(session.restart(), Route::Server(vec![initialize]));
    assert!(!session.idle(), "a replay in progress is not idle");
    let call = line(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{}}));
    assert_eq!(
        session.agent_line(call.clone()),
        Route::Nowhere,
        "held until the new server answers initialize"
    );
    assert_eq!(
        session.server_line(reply),
        Route::Server(vec![initialized, call]),
        "the replayed reply is swallowed; the agent already had one"
    );
    let answer = line(json!({"jsonrpc":"2.0","id":7,"result":{}}));
    assert_eq!(
        session.server_line(answer.clone()),
        Route::Agent(vec![answer])
    );
    assert!(session.idle());
}

#[test]
fn a_lost_server_answers_every_call_it_held_and_server_requests_are_not_tracked() {
    let mut session = Session::default();
    session.agent_line(line(
        json!({"jsonrpc":"2.0","id":"a","method":"tools/call"}),
    ));
    session.agent_line(line(
        json!({"jsonrpc":"2.0","method":"notifications/cancelled"}),
    ));
    // The server asks the agent; the agent's answer is not a call in flight.
    session.server_line(line(json!({"jsonrpc":"2.0","id":9,"method":"roots/list"})));
    session.agent_line(line(json!({"jsonrpc":"2.0","id":9,"result":{"roots":[]}})));
    let Route::Agent(errors) = session.lost() else {
        panic!("errors go to the agent");
    };
    assert_eq!(errors.len(), 1);
    let error: Value = serde_json::from_slice(&errors[0]).unwrap();
    assert_eq!(error["id"], "a");
    assert_eq!(error["error"]["message"], RESTARTED);
    assert!(session.idle());
    assert_eq!(
        session.restart(),
        Route::Nowhere,
        "no initialize to replay yet"
    );
}

#[test]
fn a_replay_sends_initialized_once_and_an_abandoned_replay_returns_held_calls() {
    let mut session = Session::default();
    let initialize = line(json!({"jsonrpc":"2.0","id":0,"method":"initialize"}));
    let initialized = line(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    session.agent_line(initialize);
    session.server_line(line(json!({"jsonrpc":"2.0","id":0,"result":{}})));
    session.restart();
    assert!(session.replaying());
    assert_eq!(session.agent_line(initialized.clone()), Route::Nowhere);
    assert_eq!(
        session.server_line(line(json!({"jsonrpc":"2.0","id":0,"result":{}}))),
        Route::Server(vec![initialized]),
        "sent once, from the saved copy"
    );

    session.restart();
    let call = line(json!({"jsonrpc":"2.0","id":3,"method":"ping"}));
    session.agent_line(call.clone());
    assert_eq!(session.abandon(), Route::Server(vec![call]));
    assert!(!session.replaying());
    assert!(
        !session.idle(),
        "the call is still in flight on the old server"
    );
}
