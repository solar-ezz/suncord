use std::cell::RefCell;

use exports::sunbird::plugin::discord_write_handler::RequestVerdict;
use sunbird::plugin::{
   discord::{Endpoint, Interceptor, Method, Pattern, Request, Route},
   discord_write::intercept_requests,
   entities::Body,
};

const CHANNELS_PREFIX: &str = "/channels/";
const ACK_SUFFIX: &str = "/ack";
const BULK_ACK_PATH: &str = "/read-states/ack-bulk";

thread_local! {
   static HOOKS: RefCell<Option<[Interceptor; 2]>> = const { RefCell::new(None) };
}

fn is_read_ack(path: &str) -> bool {
   let path = path.split(['?', '#']).next().unwrap_or(path);
   if path == BULK_ACK_PATH {
      return true;
   }
   let Some((channel, message)) = path
      .strip_prefix(CHANNELS_PREFIX)
      .and_then(|path| path.strip_suffix(ACK_SUFFIX))
      .and_then(|path| path.split_once("/messages/"))
   else {
      return false;
   };
   [channel, message]
      .into_iter()
      .all(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

struct NoReadReceipts;

#[sunbird_sdk::plugin(
   grants: [discord_write],
   description: "Prevents this client from sending message read receipts",
   version: "0.1.0",
   author: "nachtasyl",
   enabled: false,
)]
impl Plugin for NoReadReceipts {
   async fn init() -> Result<(), String> {
      let hooks =
         [(CHANNELS_PREFIX, Some(ACK_SUFFIX)), (BULK_ACK_PATH, None)].map(|(prefix, suffix)| {
            intercept_requests(
               0,
               &Route {
                  method: Some(Method::Post),
                  endpoint: Endpoint::Path(Pattern {
                     prefix: prefix.to_owned(),
                     suffix: suffix.map(str::to_owned),
                  }),
               },
            )
         });
      HOOKS.set(Some(hooks));
      Ok(())
   }

   fn discord_request(_tag: u32, request: Request, _body: &Body) -> RequestVerdict {
      if is_read_ack(&request.path) {
         RequestVerdict::Drop
      } else {
         RequestVerdict::Keep
      }
   }
}
