---
name: Pure Rust Only (No TypeScript)
description: Keep the entire SkyMux backend and tooling in pure Rust; never introduce TypeScript or Node.js.
---

Keep all server, relay, billing, and CLI code in pure Rust. Do not add `package.json`, `node_modules`, TypeScript, or Node.js sidecars.

**Why:** The user explicitly instructed: "Remember we're doing this whole thing in rust don't throw ts back in here, work around it make it all rust".

**How to apply:** Whenever integrating external services (such as Stripe, PostgreSQL, webhooks, or web pages), implement them directly in Rust crates using the workspace toolchain rather than scaffolding Node/TS templates.
