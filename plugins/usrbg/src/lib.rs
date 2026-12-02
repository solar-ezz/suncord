use std::{
   cell::RefCell,
   fmt::Write,
};

use sunbird::plugin::{
   discord::{
      Interceptor,
      Method,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::Body,
   host::defer,
   http::{
      Method as HttpMethod,
      Request as HttpRequest,
      fetch,
   },
   json::Value as Json,
   log::{
      Level,
      write,
   },
   settings::{
      Kind,
      Spec,
      SwitchSpec,
      Value,
      define,
      get,
   },
   ui::{
      open_url,
      toast,
   },
};
use sunbird_sdk::Api;

const USERS_URL: &str = "https://usrbg.is-hardly.online/users";
const REQUEST_URL: &str = "https://github.com/AutumnVN/usrbg#how-to-request-your-own-usrbg-banner";

thread_local! {
   static INTERCEPTORS: RefCell<Vec<Interceptor>> = const { RefCell::new(Vec::new()) };
   /// `USERS_URL` parsed: the endpoint, bucket, prefix and each user's etag.
   static DATA: RefCell<Option<Json>> = const { RefCell::new(None) };
}

/// The tag `init` defers the user list fetch with.
const LOAD: u32 = 0;

fn switch(key: &str, default: bool) -> bool {
   match get(key) {
      Value::Switch(on) => on,
      _ => default,
   }
}

fn text(json: &Json, key: &str) -> Option<String> {
   json.get(key)?.text()
}

/// The USRBG banner image for `user`, when they have one.
fn banner_url(user: &str) -> Option<String> {
   DATA.with_borrow(|data| {
      let data = data.as_ref()?;
      let users = data.get("users")?;
      let etag = text(&users, user)?;
      let endpoint = text(data, "endpoint")?;
      let bucket = text(data, "bucket")?;
      let prefix = text(data, "prefix")?;
      Some(format!("{endpoint}/{bucket}/{prefix}{user}?{etag}"))
   })
}

/// `a_phx_u_<hex>`, the marker Desktop unwraps back to `url` before fetching
/// it. Phoenix builds a profile's banner image URL from the `banner` field, so
/// the field holds the marker rather than a URL it would prefix with its CDN.
/// The `a_` prefix is how Discord marks an animated asset, which is what makes
/// the client request the image as a GIF and draw every frame.
fn marker(url: &str) -> String {
   let mut hex = String::with_capacity(url.len() * 2);
   for byte in url.bytes() {
      let _ = write!(hex, "{byte:02x}");
   }
   format!("a_phx_u_{hex}")
}

/// The profile's own banner, which Nitro users may already have.
fn own_banner(json: &Json) -> bool {
   ["user_profile", "guild_member_profile"].iter().any(|key| {
      json
         .get(key)
         .and_then(|profile| profile.get("banner"))
         .and_then(|banner| banner.text())
         .is_some_and(|banner| !banner.is_empty())
   })
}

fn define_settings() {
   define(&[
      Spec {
         key:         "nitroFirst".to_owned(),
         title:       "Prefer Nitro banners".to_owned(),
         description: Some("Keep a profile's own banner when it has one".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "request".to_owned(),
         title:       "Get your own banner".to_owned(),
         description: Some("Open the USRBG page on how to request a banner".to_owned()),
         kind:        Kind::Button(None),
      },
   ]);
}

async fn load() -> Result<(), String> {
   let response = fetch(HttpRequest {
      method:  HttpMethod::Get,
      url:     USERS_URL.to_owned(),
      headers: Vec::new(),
      body:    None,
   })
   .await?;
   if response.status != 200 {
      return Err(format!("users: HTTP {}", response.status));
   }
   let text = String::from_utf8(response.body).map_err(|err| err.to_string())?;
   let data = Json::parse(&text).ok_or_else(|| "users: not JSON".to_owned())?;
   DATA.with_borrow_mut(|held| *held = Some(data));
   Ok(())
}

struct Usrbg;

#[sunbird_sdk::plugin(
   grants: [discord_write, http],
   description: "Shows user banners from USRBG, allowing anyone to get a banner without Nitro",
   version: "1.0.0",
   author: "michei69",
)]
impl Plugin for Usrbg {
   async fn init() -> Result<(), String> {
      define_settings();
      INTERCEPTORS.with_borrow_mut(|held| {
         held.push(intercept_responses(0, &Route {
            method:   Some(Method::Get),
            endpoint: Api::Profile.into(),
         }));
      });
      defer(LOAD, 0);
      Ok(())
   }

   async fn deferred(tag: u32, _id: u64) {
      if tag == LOAD
         && let Err(err) = load().await
      {
         write(Level::Warn, &format!("usrbg: {err}"));
      }
   }

   async fn discord_rewrite_response(
      _tag: u32,
      request: sunbird::plugin::discord::Request,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      if !(200..300).contains(&status) {
         return None;
      }
      let url = banner_url(&request.user?.to_string())?;
      let json = body.json()?;
      if switch("nitroFirst", true) && own_banner(&json) {
         return None;
      }
      let banner = format!("\"{}\"", marker(&url));
      for key in ["user_profile", "guild_member_profile"] {
         if let Some(profile) = json.get(key) {
            profile.set("banner", &banner);
            profile.set("banner_omitted", "false");
         }
      }
      None
   }

   async fn setting_pressed(key: String) {
      if key == "request"
         && let Err(err) = open_url(REQUEST_URL)
      {
         toast(&format!("Could not open the USRBG page: {}", err.name()));
      }
   }
}
