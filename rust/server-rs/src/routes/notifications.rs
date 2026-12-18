//! Notifications and live event stream routes (`server/routes/notifications.ts`,
//! `server/index.ts`).

use std::sync::Arc;

use openmausbot_runtime::hub::ClientOptions;
use serde_json::json;

use crate::turn::App;
use crate::visibility::{MemberStreamFilter, StoreFilterCtx, Viewer, VisibleSet};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, param};

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/notifications/read-all",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("notifications"), Seg::Lit("read-all")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| {
            app.read_all_notifications(&req.viewer, req.is_admin)
        }),
    },
    RouteSpec {
        label: "POST /api/notifications/{id}/read",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("notifications"), Seg::Id, Seg::Lit("read")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.read_notification(p[0], &req.viewer, req.is_admin)
        }),
    },
    RouteSpec {
        label: "GET /api/events",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("events")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.events(&req)),
    },
    RouteSpec {
        label: "GET /api/notifications",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("notifications")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.notifications(&req.viewer, req.is_admin)),
    },
];

impl App {
    fn read_all_notifications(&self, viewer: &Viewer, is_admin: bool) -> Answer {
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.read_all_notifications_for(&visible, is_admin) {
            Ok(()) => json_answer(200, json!({ "ok": true })),
            Err(error) => failed(error),
        }
    }

    fn read_notification(&self, id: &str, viewer: &Viewer, is_admin: bool) -> Answer {
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.read_notification_for(id, &visible, is_admin) {
            Ok(true) => json_answer(200, json!({ "ok": true })),
            Ok(false) => json_answer(
                404,
                json!({ "error": "no such notification", "errorKey": "serverError.notification.missing" }),
            ),
            Err(error) => failed(error),
        }
    }

    fn events(&self, request: &Incoming<'_>) -> Answer {
        let mut store = self.store();
        let member_viewer = matches!(request.viewer, Viewer::Member { .. });
        let filter: Option<Box<dyn openmausbot_runtime::hub::FrameFilter>> = if member_viewer {
            Some(Box::new(MemberStreamFilter::new(
                request.viewer.clone(),
                &store.bots,
            )))
        } else {
            None
        };
        let options = ClientOptions {
            admin: request.is_admin,
            screens: param(request.query, "screens").as_deref() != Some("off"),
            // `threadFramesFor`: only viewers who see every bot take thread-partial frames
            // (`server/index.ts:4660`).
            thread_frames: param(request.query, "frames").as_deref() == Some("thread")
                && !member_viewer,
            member_viewer,
            session_id: request.session_id.clone(),
            filter,
            live: request
                .session_live
                .clone()
                .unwrap_or_else(|| Arc::new(|| true)),
            ..ClientOptions::default()
        };
        let since = param(request.query, "since");
        let hub = self.hub.clone();
        let mut lookup = StoreFilterCtx::MutableStore(&mut store);
        let stream = hub.subscribe_with(
            request.last_event_id.as_deref(),
            since.as_deref(),
            options,
            &mut lookup,
        );
        Answer::Events(stream)
    }

    fn notifications(&self, viewer: &Viewer, is_admin: bool) -> Answer {
        let store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.recent_notifications_for(&visible, is_admin) {
            Ok(notifications) => json_answer(200, json!({ "notifications": notifications })),
            Err(error) => failed(error),
        }
    }
}
