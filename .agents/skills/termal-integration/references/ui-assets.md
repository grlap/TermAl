# Landed UI assets

Greg's standing approval, relayed by Engram::Advisor in TermAl mailbox
b9d13887 #906 on 2026-10-16 and confirmed through Engram::Asistant
588693a8 #1093 on 2026-11-09, covers rebuilding `ui/dist` after each
landed UI change. The assigned integration owner does this from the clean
master tip outside both projects' gate windows, subject to current holds.
Other deployments require Greg's authorization. Greg performs the host
restart and operator cutover.

Build the landed UI into a separate output directory inside the repository.
Deliver hashed assets to the served `ui/dist` first and `index.html` last.
Keep the older assets while existing pages may still reference them.

Read the served entrypoint and its named asset. Verify that the response
contains the landed change and matches the delivered file, then report
the exact build identity and checks. This UI asset procedure grants no
host restart or operator cutover authority.
