use std::cell::{
   Cell,
   RefCell,
};

use exports::sunbird::plugin::rewrite_handler;
use sunbird::plugin::{
   discord::{
      Interceptor,
      Method,
      Request,
      Route,
   },
   discord_write::intercept_responses,
   entities::{
      AttachmentFlags,
      Body,
      Message,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::current_user,
   rewrite::intercept,
};
use sunbird_sdk::{
   Api,
   Event,
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "enabled",
      title = "Enable Privacy Mode",
      description = "Always conceal messages and media (even when not streaming)",
      default = true
   )]
   enabled:             bool,
   #[setting(
      key = "concealMessages",
      title = "Conceal message text",
      description = "Wrap message content in spoiler tags",
      default = true
   )]
   conceal_messages:    bool,
   #[setting(
      key = "concealMedia",
      title = "Conceal media",
      description = "Mark image, video, and other attachments as spoilers",
      default = true
   )]
   conceal_media:       bool,
   #[setting(
      key = "ignoreOwnMessages",
      title = "Ignore your own messages",
      description = "Do not conceal messages sent by your own account",
      default = false
   )]
   ignore_own_messages: bool,
   #[setting(
      key = "autoOnStream",
      title = "Auto-enable while streaming",
      description = "Automatically conceal messages and media while you are Go Live streaming",
      default = false
   )]
   auto_on_stream:      bool,
}

#[derive(Clone, Copy, sunbird_sdk::Tag)]
enum Hook {
   MessageCreate,
   MessageUpdate,
   VoiceStateUpdate,
   ChannelMessagesGet,
   ChannelMessagesPost,
   ChannelPinsGet,
   Search,
   MessagePatch,
}

thread_local! {
   static HOOKS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
   static RESPONSES: RefCell<Vec<Interceptor>> = const { RefCell::new(Vec::new()) };
   static SELF_ID: RefCell<Option<u64>> = const { RefCell::new(None) };
   static STREAMING: Cell<bool> = const { Cell::new(false) };
}

fn apply(message: &Message) {
   let opts = Options::load();
   let active = opts.enabled || (opts.auto_on_stream && STREAMING.get());
   if !active {
      return;
   }
   if opts.ignore_own_messages {
      let self_id = SELF_ID.with_borrow(|id| *id);
      if let (Some(self_id), Some(author)) = (self_id, message.author())
         && author.id() == Some(self_id)
      {
         return;
      }
   }

   if opts.conceal_media {
      for attachment in message.attachments() {
         let flags = attachment.flags();
         if !flags.contains(AttachmentFlags::IS_SPOILER) {
            let _ = attachment.set_flags(flags | AttachmentFlags::IS_SPOILER);
         }
      }
      if !message.sticker_items().is_empty() {
         let _ = message.set_sticker_items(&[]);
         if message.content().is_none_or(|c| c.is_empty()) {
            let _ = message.set_content("||[sticker]||");
         }
      }
   }

   if opts.conceal_messages
      && let Some(content) = message.content()
      && !content.is_empty()
      && content != "||[sticker]||"
   {
      let escaped = content.replace("||", "\\|\\|");
      let _ = message.set_content(&format!("||{escaped}||"));
   }
}

struct PrivacyMode;

#[sunbird_sdk::plugin(
   version: "0.1.0",
   description: "Conceal message text and media attachments behind spoilers",
   author: "sunbird",
   tags: Hook,
   settings: Options,
   grants: [rewrite, discord_write],
)]
impl Plugin for PrivacyMode {
   async fn init() -> Result<(), String> {
      SELF_ID.with_borrow_mut(|id| *id = current_user());

      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let hooks = vec![
         intercept(Hook::MessageCreate.into(), Event::MessageCreate.name(), all)?,
         intercept(Hook::MessageUpdate.into(), Event::MessageUpdate.name(), all)?,
         subscribe(Hook::VoiceStateUpdate.into(), Event::VoiceStateUpdate.name(), all)?,
      ];
      HOOKS.set(hooks);

      let responses = vec![
         intercept_responses(Hook::ChannelMessagesGet.into(), &Route {
            method:   Some(Method::Get),
            endpoint: Api::Messages.into(),
         }),
         intercept_responses(Hook::ChannelMessagesPost.into(), &Route {
            method:   Some(Method::Post),
            endpoint: Api::Messages.into(),
         }),
         intercept_responses(Hook::ChannelPinsGet.into(), &Route {
            method:   Some(Method::Get),
            endpoint: Api::Pins.into(),
         }),
         intercept_responses(Hook::Search.into(), &Route {
            method:   None,
            endpoint: Api::Search.into(),
         }),
         intercept_responses(Hook::MessagePatch.into(), &Route {
            method:   Some(Method::Patch),
            endpoint: Api::Message.into(),
         }),
      ];
      RESPONSES.set(responses);

      Ok(())
   }

   async fn gateway_event(tag: Hook, payload: &Payload) {
      if matches!(tag, Hook::VoiceStateUpdate) {
         let json = payload.json();
         let self_id = SELF_ID.with_borrow(|id| *id);
         let user_id = json.get("user_id").and_then(|id| id.unsigned());
         if self_id.is_some() && user_id == self_id {
            let streaming = json
               .get("self_stream")
               .is_some_and(|v| v.to_text() == "true");
            STREAMING.set(streaming);
         }
      }
   }

   fn rewrite(_tag: Hook, payload: &Payload) -> rewrite_handler::Verdict {
      let Some(message) = payload.message() else {
         return rewrite_handler::Verdict::Keep;
      };
      apply(&message);
      rewrite_handler::Verdict::Keep
   }

   async fn discord_rewrite_response(
      _tag: Hook,
      _request: Request,
      status: u16,
      body: &Body,
   ) -> Option<sunbird::plugin::discord::Response> {
      if !(200..300).contains(&status) {
         return None;
      }
      for message in body.messages() {
         apply(&message);
      }
      None
   }
}
