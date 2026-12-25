//! What a handler says about itself. [`of`] wraps a handler so that, asked with [`Probe`],
//! it answers with the description its signature implies instead of running: the extractors
//! are the request, the return type is the answer. Paths and methods stay the router's.

use std::any::type_name;
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{
	Extension, Multipart, OriginalUri, Path, Query, RawPathParams, Request, State,
};
use axum::handler::Handler;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, NoContent, Redirect, Response};
use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, SchemaGenerator};
use serde_json::{Value, json};

use crate::state::AppState;

/// The request extension that asks a route for its [`Described`].
#[derive(Debug, Clone, Copy)]
pub struct Probe;

/// The response extension that answers it.
#[derive(Clone)]
pub struct Described {
	/// The handler's path, `podkit_core::projects::routes::list`.
	pub handler: &'static str,
	pub steps: Arc<Vec<Step>>,
}

pub type Step = Arc<dyn Fn(&mut Operation, &mut Gens) + Send + Sync>;

/// One schema generator per direction: what `serde` accepts is not what it writes.
pub struct Gens {
	pub request: SchemaGenerator,
	pub response: SchemaGenerator,
	/// Query strings and path parameters, inlined: each field is a parameter of its own.
	pub params: SchemaGenerator,
}

impl Gens {
	#[must_use]
	pub fn new() -> Self {
		let settings = || {
			SchemaSettings::draft2020_12().with(|s| {
				s.definitions_path = "/components/schemas".into();
				s.meta_schema = None;
			})
		};
		let mut params = settings().for_deserialize();
		params.inline_subschemas = true;
		Self {
			request: settings().for_deserialize().into_generator(),
			response: settings().for_serialize().into_generator(),
			params: params.into_generator(),
		}
	}
}

impl Default for Gens {
	fn default() -> Self {
		Self::new()
	}
}

/// A body: its media type, its schema and, for a request, whether it must be there.
#[derive(Debug, Clone)]
pub struct Content {
	pub media: &'static str,
	pub schema: Value,
	pub required: bool,
}

/// One method on one path, as far as the handler knows it.
#[derive(Debug, Default)]
pub struct Operation {
	/// The path parameters in order, when the handler names types for them.
	pub path_types: Vec<Value>,
	/// Query and header parameters, as OpenAPI parameter objects.
	pub params: Vec<Value>,
	pub body: Option<Content>,
	pub status: Option<u16>,
	pub response: Option<Content>,
	/// Other statuses with a JSON body of their own.
	pub others: Vec<(u16, Value)>,
	/// Vendor extensions (`x-podkit-…`).
	pub extensions: Vec<(&'static str, Value)>,
	/// A credential is asked for.
	pub authenticated: bool,
}

/// The schema of bytes that are not JSON.
fn binary() -> Value {
	json!({ "type": "string", "format": "binary" })
}

impl Operation {
	fn request(&mut self, media: &'static str, schema: Value) {
		self.body = Some(Content {
			media,
			schema,
			required: true,
		});
	}

	fn answer(&mut self, media: &'static str, schema: Value) {
		self.response = Some(Content {
			media,
			schema,
			required: true,
		});
	}
}

fn request_schema<T: JsonSchema>(g: &mut Gens) -> Value {
	g.request.subschema_for::<T>().to_value()
}

fn response_schema<T: JsonSchema>(g: &mut Gens) -> Value {
	g.response.subschema_for::<T>().to_value()
}

/// Each field of `T` as a query parameter.
fn query_of<T: JsonSchema>(op: &mut Operation, g: &mut Gens) {
	let schema = g.params.subschema_for::<T>().to_value();
	// A flattened or tagged query has its fields in branches.
	let branches = ["allOf", "anyOf", "oneOf"]
		.iter()
		.filter_map(|k| schema.get(*k).and_then(Value::as_array))
		.flatten();
	for object in std::iter::once(&schema).chain(branches) {
		let Some(properties) = object.get("properties").and_then(Value::as_object) else {
			continue;
		};
		let required = object.get("required").and_then(Value::as_array);
		for (name, schema) in properties {
			if op.params.iter().any(|p| p["name"] == *name) {
				continue;
			}
			let mut schema = schema.clone();
			let mut param = json!({ "name": name, "in": "query" });
			if let Some(text) = schema.as_object_mut().and_then(|s| s.remove("description")) {
				param["description"] = text;
			}
			param["required"] = json!(required.is_some_and(|r| r.iter().any(|n| n == name)));
			param["schema"] = schema;
			op.params.push(param);
		}
	}
}

/// An extractor: what it takes from the request.
pub trait Input {
	fn describe(_op: &mut Operation, _g: &mut Gens) {}
}

/// Extractors the description leaves out: they read the state or the connection, not the
/// request the client writes.
macro_rules! silent {
	($($ty:ty),* $(,)?) => {$(
		impl Input for $ty {}
	)*};
}
silent!(HeaderMap, Method, Uri, OriginalUri, RawPathParams);
silent!(tower_cookies::Cookies);

macro_rules! credential {
	($($ty:ty),*) => {$(
		impl Input for $ty {
			fn describe(op: &mut Operation, _g: &mut Gens) {
				op.authenticated = true;
			}
		}
	)*};
}
credential!(crate::auth::AuthUser, crate::auth::SessionToken);
impl<T> Input for State<T> {}
impl<T> Input for Extension<T> {}
impl<T> Input for axum::extract::ConnectInfo<T> {}

impl<T: JsonSchema> Input for Path<T> {
	fn describe(op: &mut Operation, g: &mut Gens) {
		let schema = g.params.subschema_for::<T>().to_value();
		op.path_types = match schema.get("prefixItems").and_then(Value::as_array) {
			Some(items) => items.clone(),
			None => vec![schema],
		};
	}
}

impl<T: JsonSchema> Input for Query<T> {
	fn describe(op: &mut Operation, g: &mut Gens) {
		query_of::<T>(op, g);
	}
}

impl<T: JsonSchema> Input for Json<T> {
	fn describe(op: &mut Operation, g: &mut Gens) {
		let schema = request_schema::<T>(g);
		op.request("application/json", schema);
	}
}

/// `Option<Json<T>>` and its like: the same, and it may be left out.
impl<T: Input> Input for Option<T> {
	fn describe(op: &mut Operation, g: &mut Gens) {
		T::describe(op, g);
		if let Some(body) = &mut op.body {
			body.required = false;
		}
	}
}

impl<T: Input, E> Input for Result<T, E> {
	fn describe(op: &mut Operation, g: &mut Gens) {
		T::describe(op, g);
	}
}

impl Input for Multipart {
	fn describe(op: &mut Operation, _g: &mut Gens) {
		op.request(
			"multipart/form-data",
			json!({ "type": "object", "properties": { "file": binary() }, "required": ["file"] }),
		);
	}
}

macro_rules! raw_body {
	($($ty:ty),*) => {$(
		impl Input for $ty {
			fn describe(op: &mut Operation, _g: &mut Gens) {
				op.request("application/octet-stream", binary());
			}
		}
	)*};
}
raw_body!(Bytes, Body, Request);

impl Input for String {
	fn describe(op: &mut Operation, _g: &mut Gens) {
		op.request("text/plain", json!({ "type": "string" }));
	}
}

impl Input for WebSocketUpgrade {
	fn describe(op: &mut Operation, _g: &mut Gens) {
		op.status = Some(101);
		op.extensions.push(("x-podkit-websocket", json!(true)));
	}
}

/// A return type: the status and body of a successful answer. Errors are the same
/// everywhere and are added by the writer of the document.
pub trait Output {
	fn describe(op: &mut Operation, g: &mut Gens);
}

impl<T: JsonSchema> Output for Json<T> {
	fn describe(op: &mut Operation, g: &mut Gens) {
		op.status.get_or_insert(200);
		let schema = response_schema::<T>(g);
		op.answer("application/json", schema);
	}
}

/// The status is a value, not a type: the route says it with [`Documented::status`].
impl<T: Output> Output for (StatusCode, T) {
	fn describe(op: &mut Operation, g: &mut Gens) {
		T::describe(op, g);
		op.status = None;
	}
}

impl Output for StatusCode {
	fn describe(_op: &mut Operation, _g: &mut Gens) {}
}

impl Output for () {
	fn describe(op: &mut Operation, _g: &mut Gens) {
		op.status = Some(200);
	}
}

impl Output for NoContent {
	fn describe(op: &mut Operation, _g: &mut Gens) {
		op.status = Some(204);
	}
}

impl<T: Output, E> Output for Result<T, E> {
	fn describe(op: &mut Operation, g: &mut Gens) {
		T::describe(op, g);
	}
}

macro_rules! text {
	($($ty:ty),*) => {$(
		impl Output for $ty {
			fn describe(op: &mut Operation, _g: &mut Gens) {
				op.status.get_or_insert(200);
				op.answer("text/plain", json!({ "type": "string" }));
			}
		}
	)*};
}
text!(String, &'static str);

impl<T> Output for Html<T> {
	fn describe(op: &mut Operation, _g: &mut Gens) {
		op.status.get_or_insert(200);
		op.answer("text/html", json!({ "type": "string" }));
	}
}

impl Output for Redirect {
	fn describe(op: &mut Operation, _g: &mut Gens) {
		op.status = Some(303);
	}
}

/// The extractors of a handler, by the type parameter of its [`Handler`] impl.
pub trait Inputs<T> {
	fn describe(op: &mut Operation, g: &mut Gens);
}

/// The return type of a handler function.
pub trait Returns<T> {
	fn describe(op: &mut Operation, g: &mut Gens);
}

macro_rules! arities {
	($($ty:ident),*) => {
		impl<H, M, $($ty: Input),*> Inputs<(M, $($ty,)*)> for H {
			#[allow(unused_variables)]
			fn describe(op: &mut Operation, g: &mut Gens) {
				$($ty::describe(op, g);)*
			}
		}

		impl<H, F, R, M, $($ty),*> Returns<(M, $($ty,)*)> for H
		where
			H: FnOnce($($ty),*) -> F,
			F: Future<Output = R>,
			R: Output,
		{
			fn describe(op: &mut Operation, g: &mut Gens) {
				R::describe(op, g);
			}
		}
	};
}
arities!();
arities!(T1);
arities!(T1, T2);
arities!(T1, T2, T3);
arities!(T1, T2, T3, T4);
arities!(T1, T2, T3, T4, T5);
arities!(T1, T2, T3, T4, T5, T6);
arities!(T1, T2, T3, T4, T5, T6, T7);

/// A handler and its description.
#[derive(Clone)]
pub struct Documented<H> {
	handler: H,
	steps: Vec<Step>,
}

/// `handler`, described by its extractors and its return type.
pub fn of<H, T>(handler: H) -> Documented<H>
where
	H: Handler<T, AppState> + Inputs<T> + Returns<T>,
	T: 'static,
{
	Documented {
		handler,
		steps: vec![
			Arc::new(<H as Inputs<T>>::describe),
			Arc::new(<H as Returns<T>>::describe),
		],
	}
}

/// `handler` with its request described; the route says what it answers.
pub fn opaque<H, T>(handler: H) -> Documented<H>
where
	H: Handler<T, AppState> + Inputs<T>,
	T: 'static,
{
	Documented {
		handler,
		steps: vec![Arc::new(<H as Inputs<T>>::describe)],
	}
}

impl<H> Documented<H> {
	#[must_use]
	fn step(mut self, step: impl Fn(&mut Operation, &mut Gens) + Send + Sync + 'static) -> Self {
		self.steps.push(Arc::new(step));
		self
	}

	/// The status of success.
	#[must_use]
	pub fn status(self, status: u16) -> Self {
		self.step(move |op, _| op.status = Some(status))
	}

	/// Answers as `R` would.
	#[must_use]
	pub fn returns<R: Output + 'static>(self) -> Self {
		self.step(R::describe)
	}

	/// Answers `T` as JSON.
	#[must_use]
	pub fn json<T: JsonSchema + 'static>(self) -> Self {
		self.step(<Json<T> as Output>::describe)
	}

	/// Reads `T` as the JSON body, for a handler that parses it itself.
	#[must_use]
	pub fn body<T: JsonSchema + 'static>(self) -> Self {
		self.step(<Json<T> as Input>::describe)
	}

	/// As [`Self::body`], and the body may be left out.
	#[must_use]
	pub fn optional_body<T: JsonSchema + 'static>(self) -> Self {
		self.step(<Option<Json<T>> as Input>::describe)
	}

	/// Reads `T` from the query string, for a handler that parses it itself.
	#[must_use]
	pub fn query<T: JsonSchema + 'static>(self) -> Self {
		self.step(query_of::<T>)
	}

	/// Takes raw bytes of this media type.
	#[must_use]
	pub fn upload(self, media: &'static str) -> Self {
		self.step(move |op, _| op.request(media, binary()))
	}

	/// Answers a file of this media type.
	#[must_use]
	pub fn download(self, media: &'static str) -> Self {
		self.step(move |op, _| {
			op.status.get_or_insert(200);
			op.answer(media, binary());
		})
	}

	/// Answers a stream of this media type whose items are `T`, named in `x-podkit-stream`.
	#[must_use]
	fn stream<T: JsonSchema + 'static>(self, media: &'static str, kind: &'static str) -> Self {
		self.step(move |op, g| {
			op.status.get_or_insert(200);
			op.answer(media, json!({ "type": "string" }));
			let item = response_schema::<T>(g);
			op.extensions
				.push(("x-podkit-stream", json!({ "kind": kind, "item": item })));
		})
	}

	/// Server-sent events whose `data` is `T` as JSON.
	#[must_use]
	pub fn sse<T: JsonSchema + 'static>(self) -> Self {
		self.stream::<T>("text/event-stream", "sse")
	}

	/// One `T` as JSON per line.
	#[must_use]
	pub fn ndjson<T: JsonSchema + 'static>(self) -> Self {
		self.stream::<T>("application/x-ndjson", "ndjson")
	}

	/// Also answers `status` with `T` as JSON, or with nothing for `()`.
	#[must_use]
	pub fn also<T: JsonSchema + 'static>(self, status: u16) -> Self {
		self.step(move |op, g| {
			let schema = response_schema::<T>(g);
			op.others.push((status, schema));
		})
	}

	/// A request header the handler reads.
	#[must_use]
	pub fn header(self, name: &'static str, required: bool, description: &'static str) -> Self {
		self.step(move |op, _| {
			op.params.push(json!({
				"name": name,
				"in": "header",
				"required": required,
				"description": description,
				"schema": { "type": "string" },
			}));
		})
	}

	/// A credential is asked for, by a handler that reads it itself.
	#[must_use]
	pub fn authenticated(self) -> Self {
		self.step(|op, _| op.authenticated = true)
	}
}

impl<H, T, S> Handler<T, S> for Documented<H>
where
	H: Handler<T, S>,
	T: 'static,
	S: Send + Sync + 'static,
{
	type Future = Pin<Box<dyn Future<Output = Response> + Send>>;

	fn call(self, req: Request, state: S) -> Self::Future {
		if req.extensions().get::<Probe>().is_some() {
			let mut response = StatusCode::OK.into_response();
			response.extensions_mut().insert(Described {
				handler: type_name::<H>(),
				steps: Arc::new(self.steps),
			});
			return Box::pin(ready(response));
		}
		Box::pin(self.handler.call(req, state))
	}
}
