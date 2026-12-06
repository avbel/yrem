use yrem::topic::dated_topic;

#[test]
fn state_lines_name_their_topic() {
    let cases = [
        (
            "Fluidd prod deploy 2026-12-04 ~16:03 UTC: every service at 6de7a092",
            Some("fluidd prod deploy"),
        ),
        (
            "Prod deploy 2026-12-01 ~13:36 UTC: fluidd now runs 5c443977",
            Some("prod deploy"),
        ),
        (
            "Fluidd preprod 2026-11-16: main fast-forwarded to a79a2328",
            Some("fluidd preprod"),
        ),
        (
            "Fluidd open item C5 (as of 2026-10-09): deployment never checked",
            Some("fluidd open item c5"),
        ),
        (
            "Vaultkeeper Windows browser-extension work, state at 2026-11-19 ~13:25 UTC",
            Some("vaultkeeper windows browser-extension work"),
        ),
    ];
    for (text, want) in cases {
        assert_eq!(dated_topic(text).as_deref(), want, "{text}");
    }
}

#[test]
fn rules_notes_and_sentences_have_no_topic() {
    for text in [
        "Fluidd preprod deploy rule (user, 2026-11-12, to enable rollback): run the script",
        "Fluidd task rule (user, 2026-11-13 on #367): don't create new tasks",
        "Fluidd #616 (2026-12-04): at 5,000 items the check costs 9 ms",
        "Fluidd #388/#389 (commit ca4413d1 on develop, 2026-11-17, NOT deployed)",
        "Fluidd 2026-12-03 ~09:45 UTC: Monaco Legend Auctions switched on",
        "Fluidd task #158 user decisions 2026-10-23: redeploy the NAS stack",
        "Fluidd task-loop workflow (user, from 2026-10-29): each task gets a worker",
        "Fluidd business model (founder message 2026-11-10, replaces the free tier)",
        "Releases ship on Tuesdays",
        "Meeting with Alice 2026-12-04: agreed on the invoice format",
        "2026-12-04 deploy went fine",
        "Fluidd prod deploy 20261204 at noon",
    ] {
        assert_eq!(dated_topic(text), None, "{text}");
    }
}
