//! The built-in images, pinned by digest; a podkit release refreshes them.

/// One built-in image.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Template {
	pub name: &'static str,
	pub image: &'static str,
}

pub const TEMPLATES: [Template; 7] = [
	Template {
		name: "base",
		image: "docker.io/library/debian:stable-slim@sha256:09afc6087a444deec19abd798c3329eb75ced50e45e37455e4fe638ef4bc84db",
	},
	Template {
		name: "python",
		image: "docker.io/library/python:3.13-slim@sha256:8ecf205d1da0963036b80808e1d91b2a92c6eb305ecf9e663b5b4934e33d0f1f",
	},
	Template {
		name: "node",
		image: "docker.io/library/node:22-slim@sha256:c88745c2d38bc82ba20d2bdfdb18423b1d2b8968dbcfc6dbae140044ed14b31e",
	},
	Template {
		name: "bun",
		image: "docker.io/oven/bun:1-slim@sha256:87bb0c95059d336a4f0eeb75385e4035a6027e7323ac0d91587c2fa83e44123d",
	},
	Template {
		name: "go",
		image: "docker.io/library/golang:1-bookworm@sha256:d545147393d9f53226bb60624f0f53a6173493c9d3eb456ec800e15b9152036e",
	},
	Template {
		name: "rust",
		image: "docker.io/library/rust:1-slim@sha256:ad7ede69a91f2774ba938f9beeb7971568f056854f269b7be7b27cfb4d72062e",
	},
	Template {
		name: "alpine",
		image: "docker.io/library/alpine:3.21@sha256:bc21487101ae47172509130ee1092cc273a831968d64b617776d1f69c81e42ab",
	},
];
