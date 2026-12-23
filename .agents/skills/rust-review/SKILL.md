---
name: rust-review
description: >-
  Review SkyMux code and report findings by severity. Use for a branch, pull
  request, diff or file, before merging, or when asked what is wrong with code.
---

# Reviewing a change

Report what to fix. Edit the code only when asked to.

## 1. Pin the scope

For a branch, read `git diff origin/main...HEAD` and the request it answers. Read the code around each
hunk, and the callers of anything whose behavior changed. Run the tests and Clippy; report their
result, not their output.

## 2. Ask two separate questions

**Does it do what was asked?** List what is missing, what is only partly done, and what was added
without being asked for.

**Is it right?** Check in this order:

1. **Security:** website encryption, blocked destinations, authentication, and secrets in logs, errors
   or `Debug` output.
2. **Hostile input:** can a frame, header, URL or C pointer reach an `unwrap`, an index, a wrapping
   `as` cast, or an allocation whose size the sender chooses?
3. **Async:** a lock held across `.await`, a task nobody stops, a queue with no limit, work lost when
   a `select!` branch is dropped.
4. **Streams:** order within a stream, `FIN` after `DATA`, one slow reader holding up the others, and
   what happens when the carrier dies halfway.
5. **Callers:** when a name, flag, setting, wire format or the C header changed, does everything in the
   repository use the new form, and is the old one gone? Check the mobile and Mac apps, scripts,
   workflows and docs.
6. **Speed:** a copy, allocation or system call added per frame. Ask for the `skymux-eval` numbers.
7. **Tests:** would any test fail if this change were reverted?
8. **Clarity:** names, duplicated logic, and options nothing uses.

## 3. Report

Put the most serious finding first. For each one give the file and line, what goes wrong with a
concrete example, and the fix. Mark what you confirmed by running it and what you only read. Leave out
anything the formatter or Clippy already catches. If you found nothing, say so and say what you
checked.
