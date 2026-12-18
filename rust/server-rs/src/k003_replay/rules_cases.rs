//! The K003 replay of `server/audience.ts`, `server/drivers/team-tools.ts`,
//! `server/drivers/agents-person-tools.ts` and `isLinkedId` (`server/bot-link/protocol.ts`).

use std::cell::RefCell;
use std::collections::HashSet;

use serde_json::{Value, json};

use super::{Tally, cases, fixture, idx, obj, opt, opt_str, or_null, strings};
use crate::agents_person_tools::{PERSON_TOOL_NAMES, call_person_tool, person_tool_definitions};
use crate::audience::{
    AudienceViewer, audience_includes, audience_member, audience_room, base_bot_id, is_layer_id,
    layer_audience, layer_id, may_read, member_audience, parse_audience, room_audience,
    thread_audience_from, writes_into,
};
use crate::bot_link_protocol::is_linked_id;
use crate::team_tools::{TEAM_TOOLS_FAILED, failed_custom_mcp, team_tools_failed};

// ---- server/audience.ts ----------------------------------------------------------------------

#[test]
fn audience_matches_the_original() {
    let mut tally = Tally::new("parseAudience");
    for (index, row) in cases("parseAudience").iter().enumerate() {
        tally.check(index, &or_null(parse_audience(&row[0])), &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("audienceParts");
    for (index, row) in cases("audienceParts").iter().enumerate() {
        let audience = row[0].as_str().expect("audience");
        let got = json!([
            audience,
            room_audience(audience),
            member_audience(audience),
            or_null(audience_room(audience)),
            or_null(audience_member(audience)),
            writes_into(audience),
        ]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let mut tally = Tally::new("mayRead");
    for (index, row) in cases("mayRead").iter().enumerate() {
        let got = may_read(row[0].as_str().unwrap(), row[1].as_str().unwrap());
        tally.check(index, &json!(got), &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("audienceIncludes");
    for (index, row) in cases("audienceIncludes").iter().enumerate() {
        let rooms = strings(&row[3]);
        let asked = RefCell::new(Vec::<String>::new());
        let sees_room = |id: &str| {
            asked.borrow_mut().push(id.to_owned());
            rooms.iter().any(|room| room == id)
        };
        let viewer = AudienceViewer {
            admin: row[1].as_bool().unwrap(),
            person: row[2].as_str(),
            sees_room: &sees_room,
        };
        let answer = audience_includes(row[0].as_str().unwrap(), &viewer);
        tally.check(
            index,
            &json!([answer, asked.take()]),
            &json!([row[4], row[5]]),
        );
    }
    tally.finish();

    let mut tally = Tally::new("layerId");
    for (index, row) in cases("layerId").iter().enumerate() {
        let got = layer_id(row[0].as_str().unwrap(), row[1].as_str().unwrap());
        tally.check(index, &json!(got), &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("layer");
    for (index, row) in cases("layer").iter().enumerate() {
        let id = row[0].as_str().unwrap();
        let got = json!([id, is_layer_id(id), base_bot_id(id), layer_audience(id)]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let mut tally = Tally::new("threadAudienceFrom");
    for (index, row) in cases("threadAudienceFrom").iter().enumerate() {
        let markers: HashSet<String> = strings(&row[2]).into_iter().collect();
        let got = thread_audience_from(row[0].as_str(), opt_str(&row[1]), &markers);
        tally.check(index, &json!(got), &row[3]);
    }
    tally.finish();
}

// ---- server/drivers/team-tools.ts and server/drivers/agents-person-tools.ts ------------------

#[test]
fn team_tools_match_the_original() {
    let mut tally = Tally::new("teamToolsFailed");
    for (index, row) in cases("teamToolsFailed").iter().enumerate() {
        tally.check(index, &json!(team_tools_failed(&row[0])), &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("failedCustomMcp");
    for (index, row) in cases("failedCustomMcp").iter().enumerate() {
        let custom = opt(&row[1]).and_then(Value::as_object);
        let got = failed_custom_mcp(&row[0], custom);
        tally.check(index, &Value::Object(got), &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("teamToolsConstants");
    tally.check(
        0,
        &json!([TEAM_TOOLS_FAILED]),
        fixture("teamToolsConstants"),
    );
    tally.finish();
}

#[test]
fn person_tool_matches_the_original() {
    let args = cases("personArgs");
    let mut tally = Tally::new("callPersonTool");
    for (index, row) in cases("callPersonTool").iter().enumerate() {
        let arg = obj(&args[idx(&row[0])]);
        let ok = row[1][0].as_bool().unwrap();
        let body = row[1][1].clone();
        let mut request = Value::Null;
        let mut api = |path: &str, method: &str, text: &str| {
            request = json!([path, method, text]);
            (ok, body.clone())
        };
        let result = match call_person_tool(&arg, &mut api) {
            Ok(result) => json!({ "ok": result.to_value() }),
            Err(error) => json!({ "throw": error }),
        };
        tally.check(index, &json!([request, result]), &json!([row[2], row[3]]));
    }
    tally.finish();

    let mut tally = Tally::new("personToolConstants");
    let got = json!([PERSON_TOOL_NAMES, person_tool_definitions()]);
    tally.check(0, &got, fixture("personToolConstants"));
    tally.finish();
}

// ---- server/bot-link/protocol.ts ---------------------------------------------------------------

#[test]
fn linked_ids_match_the_original() {
    let mut tally = Tally::new("isLinkedId");
    for (index, row) in cases("isLinkedId").iter().enumerate() {
        tally.check(index, &json!(is_linked_id(opt_str(&row[0]))), &row[1]);
    }
    tally.finish();
}
