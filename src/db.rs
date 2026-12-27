use chrono::{Duration, Local};
use rusqlite::{params, Connection};
use std::path::Path;

#[cfg(test)]
pub fn initialize(path: &Path) -> Result<(), String> {
    initialize_with_mode(path, true)
}

pub fn initialize_cache(path: &Path) -> Result<(), String> {
    initialize_with_mode(path, false)
}

fn initialize_with_mode(path: &Path, seed: bool) -> Result<(), String> {
    let connection = crate::storage::open(path)?;
    connection
        .execute_batch(concat!(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
    ",
            "         CREATE TABLE IF NOT EXISTS threads (
                 id ",
            "TEXT PRIMARY KEY,
                 folder TEXT NOT NULL,
             ",
            "    sender TEXT NOT NULL,
                 sender_email TEXT NOT NULL,",
            "
                 initials TEXT NOT NULL,
                 color TEXT ",
            "NOT NULL,
                 subject TEXT NOT NULL,
                 ",
            "preview TEXT NOT NULL,
                 body_html TEXT NOT NULL,
     ",
            "            received_at TEXT NOT NULL,
                 time_label ",
            "TEXT NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0,
   ",
            "              attachment INTEGER NOT NULL DEFAULT 0,
                 ",
            "attachments TEXT NOT NULL DEFAULT '[]',
                 flagged ",
            "INTEGER NOT NULL DEFAULT 0,
                 focused INTEGER NOT NULL ",
            "DEFAULT 1
             );
             CREATE VIRTUAL TABLE IF NOT ",
            "EXISTS thread_search USING fts5(
                 id UNINDEXED, ",
            "subject, sender, preview, tokenize = 'unicode61'
             );
     ",
            "        CREATE TABLE IF NOT EXISTS events (
                 id TEXT ",
            "PRIMARY KEY,
                 title TEXT NOT NULL,
                 ",
            "starts_at TEXT NOT NULL,
                 ends_at TEXT NOT NULL,
     ",
            "            location TEXT NOT NULL,
                 color TEXT NOT ",
            "NULL DEFAULT '#5b7cfa',
                 description TEXT NOT NULL ",
            "DEFAULT '',
                 organizer TEXT NOT NULL DEFAULT '',
     ",
            "            attendees_json TEXT NOT NULL DEFAULT '[]',
               ",
            "  rsvp_status TEXT NOT NULL DEFAULT '',
                 ",
            "recurrence_rule TEXT NOT NULL DEFAULT '',
                 ",
            "reminder_minutes INTEGER
             );
             CREATE TABLE IF ",
            "NOT EXISTS messages (
                 id TEXT PRIMARY KEY,
          ",
            "       thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE ",
            "CASCADE,
                 sender TEXT NOT NULL,
                 ",
            "sender_email TEXT NOT NULL,
                 recipient TEXT NOT NULL ",
            "DEFAULT '',
                 cc TEXT NOT NULL DEFAULT '',
            ",
            "     initials TEXT NOT NULL DEFAULT '',
                 color TEXT ",
            "NOT NULL DEFAULT '#7181d9',
                 received_at TEXT NOT ",
            "NULL,
                 body_html TEXT NOT NULL,
                 ",
            "unread INTEGER NOT NULL DEFAULT 0,
                 ",
            "read_receipt_requested INTEGER NOT NULL DEFAULT 0,
                 ",
            "read_receipt_sent INTEGER NOT NULL DEFAULT 0
             );
         ",
            "    CREATE INDEX IF NOT EXISTS messages_thread_order ON messages(",
            "thread_id, received_at);
             CREATE TABLE IF NOT EXISTS ",
            "attachments (
                 id TEXT PRIMARY KEY,
                 ",
            "message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  ",
            "               filename TEXT NOT NULL,
                 mime_type ",
            "TEXT NOT NULL,
                 size_bytes INTEGER NOT NULL DEFAULT 0,",
            "
                 inline INTEGER NOT NULL DEFAULT 0
             );
  ",
            "           CREATE TABLE IF NOT EXISTS categories (
                 ",
            "id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
            ",
            "     color TEXT NOT NULL
             );
             CREATE TABLE IF ",
            "NOT EXISTS thread_categories (
                 thread_id TEXT NOT ",
            "NULL REFERENCES threads(id) ON DELETE CASCADE,
                 ",
            "category_id TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,",
            "
                 PRIMARY KEY (thread_id, category_id)
             );",
        ))
        .map_err(|error| error.to_string())?;

    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS imap_headers (
                thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
                message_id TEXT NOT NULL,
                in_reply_to TEXT NOT NULL,
                references_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS draft_reply_links (
                draft_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
                reply_to_id TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS imap_sync_state (
                folder TEXT PRIMARY KEY,
                uid_validity INTEGER NOT NULL,
                highest_modseq TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS gmail_label_members (
                label_id TEXT NOT NULL,
                gmail_id TEXT NOT NULL,
                PRIMARY KEY (label_id, gmail_id)
            );
            CREATE TABLE IF NOT EXISTS gmail_imap_ids (
                thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
                gmail_id TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS offline_flags (
                thread_id TEXT NOT NULL,
                kind TEXT NOT NULL CHECK (kind IN ('unread', 'flagged')),
                value INTEGER NOT NULL,
                original_value INTEGER NOT NULL,
                revision INTEGER NOT NULL DEFAULT 1,
                state TEXT NOT NULL DEFAULT 'pending',
                error TEXT,
                PRIMARY KEY (thread_id, kind)
            );
            CREATE TABLE IF NOT EXISTS offline_moves (
                thread_id TEXT PRIMARY KEY,
                destination TEXT NOT NULL CHECK (destination IN ('archive', 'junk', 'deleted')),
                state TEXT NOT NULL DEFAULT 'pending',
                error TEXT
            );
            CREATE TABLE IF NOT EXISTS local_categories (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                color TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS local_thread_categories (
                thread_id TEXT NOT NULL,
                category_id TEXT NOT NULL REFERENCES local_categories(id) ON DELETE CASCADE,
                PRIMARY KEY (thread_id, category_id)
            );
            CREATE TABLE IF NOT EXISTS local_priorities (
                message_key TEXT PRIMARY KEY
            );
            CREATE TABLE IF NOT EXISTS mail_reminders (
                thread_id TEXT PRIMARY KEY,
                due_at INTEGER NOT NULL,
                notified INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS imap_history (
                folder TEXT PRIMARY KEY,
                uid_validity INTEGER NOT NULL,
                before_uid INTEGER NOT NULL,
                complete INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS gmail_history_state (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                history_id TEXT NOT NULL,
                full_sync_at INTEGER NOT NULL
            );",
        )
        .map_err(|error| error.to_string())?;
    ensure_event_columns(&connection)?;
    ensure_move_columns(&connection)?;

    let schema_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;

    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if seed && count == 0 {
        seed_demo(&connection)?;
    }
    migrate_legacy_threads(&connection)?;
    if seed {
        seed_categories(&connection)?;
        seed_conversation_example(&connection)?;
        seed_calendar_metadata(&connection)?;
    }
    if schema_version < 2 {
        rebuild_search_index(&connection)?;
    }
    connection
        .pragma_update(None, "user_version", 2)
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn ensure_move_columns(connection: &Connection) -> Result<(), String> {
    let mut statement = connection
        .prepare("PRAGMA table_info(offline_moves)")
        .map_err(|error| error.to_string())?;
    let existing = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    for (name, definition) in [
        ("undo_token", "TEXT"),
        ("not_before", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !existing.iter().any(|column| column == name) {
            connection
                .execute_batch(&format!(
                    "ALTER TABLE offline_moves ADD COLUMN {name} {definition}"
                ))
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn ensure_event_columns(connection: &Connection) -> Result<(), String> {
    let columns = [
        ("description", "TEXT NOT NULL DEFAULT ''"),
        ("organizer", "TEXT NOT NULL DEFAULT ''"),
        ("attendees_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("rsvp_status", "TEXT NOT NULL DEFAULT ''"),
        ("recurrence_rule", "TEXT NOT NULL DEFAULT ''"),
        ("reminder_minutes", "INTEGER"),
        ("all_day", "INTEGER NOT NULL DEFAULT 0"),
    ];
    let mut statement = connection
        .prepare("PRAGMA table_info(events)")
        .map_err(|error| error.to_string())?;
    let existing = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    for (name, definition) in columns {
        if !existing.iter().any(|column| column == name) {
            connection
                .execute_batch(&format!(
                    "ALTER TABLE events ADD COLUMN {name} {definition}"
                ))
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn migrate_legacy_threads(connection: &Connection) -> Result<(), String> {
    let mut statement = connection
        .prepare(concat!(
            "SELECT id,folder,sender,sender_email,initials,color,subject,preview,",
            "body_html,received_at,unread,attachments
             FROM threads ",
            "WHERE NOT EXISTS (SELECT 1 FROM messages WHERE messages.thread_id=",
            "threads.id)",
        ))
        .map_err(|error| error.to_string())?;
    let legacy = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)? != 0,
                row.get::<_, String>(11)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);

    for (
        id,
        folder,
        sender,
        sender_email,
        initials,
        color,
        _subject,
        preview,
        body_html,
        received_at,
        unread,
        attachments_json,
    ) in legacy
    {
        let recipient = if folder == "sent" || folder == "drafts" {
            preview.split('·').next().unwrap_or("").trim().to_string()
        } else {
            "Alex Morgan <alex@northstar.example>".to_string()
        };
        let message_id = format!("legacy-{id}");
        connection
            .execute(
                concat!(
                    "INSERT OR IGNORE INTO messages (id,thread_id,sender,sender_email,",
                    "recipient,cc,initials,color,received_at,body_html,unread)
            ",
                    "     VALUES (?1,?2,?3,?4,?5,'',?6,?7,?8,?9,?10)",
                ),
                params![
                    message_id,
                    id,
                    sender,
                    sender_email,
                    recipient,
                    initials,
                    color,
                    received_at,
                    body_html,
                    unread,
                ],
            )
            .map_err(|error| error.to_string())?;
        let filenames = serde_json::from_str::<Vec<String>>(&attachments_json).unwrap_or_default();
        for (index, filename) in filenames.iter().enumerate() {
            let (mime_type, size_bytes) = mock_attachment_metadata(filename);
            connection
                .execute(
                    concat!(
                        "INSERT OR IGNORE INTO attachments (id,message_id,filename,mime_type,",
                        "size_bytes,inline)
                     VALUES (?1,?2,?3,?4,?5,0)",
                    ),
                    params![
                        format!("{message_id}-attachment-{index}"),
                        message_id,
                        filename,
                        mime_type,
                        size_bytes,
                    ],
                )
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn mock_attachment_metadata(filename: &str) -> (&'static str, i64) {
    match filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => ("application/pdf", 2_457_600),
        "fig" => ("application/octet-stream", 5_120_000),
        "docx" => (
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            38_400,
        ),
        "pptx" => (
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            5_120_000,
        ),
        "png" => ("image/png", 512_000),
        "jpg" | "jpeg" => ("image/jpeg", 768_000),
        _ => ("application/octet-stream", 0),
    }
}

fn seed_categories(connection: &Connection) -> Result<(), String> {
    for (id, name, color) in [
        ("atlas", "Projekt Atlas", "#7668d8"),
        ("urgent", "Pilne", "#d86f78"),
        ("team", "Zespół", "#58a582"),
        ("follow-up", "Do odpowiedzi", "#d89a4d"),
    ] {
        connection
            .execute(
                "INSERT OR IGNORE INTO categories (id,name,color) VALUES (?1,?2,?3)",
                params![id, name, color],
            )
            .map_err(|error| error.to_string())?;
    }
    for (thread_id, category_id) in [
        ("m-101", "atlas"),
        ("m-101", "follow-up"),
        ("m-102", "urgent"),
        ("m-102", "atlas"),
        ("m-104", "team"),
        ("m-105", "atlas"),
    ] {
        connection
            .execute(
                concat!(
                    "INSERT OR IGNORE INTO thread_categories (thread_id,category_id)
      ",
                    "           SELECT ?1,?2 WHERE EXISTS (SELECT 1 FROM threads WHERE id=",
                    "?1)",
                ),
                params![thread_id, category_id],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn seed_conversation_example(connection: &Connection) -> Result<(), String> {
    let message_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id='m-101'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if message_count < 2 {
        let now = Local::now();
        for (id, sender, email, initials, color, minutes, body) in [
            (
                "m-101-history-1",
                "Marek Zieliński",
                "marek@northstar.example",
                "MZ",
                "#7d96c9",
                52,
                concat!(
                    "<p>Przejrzałem warianty. Proponuję uprościć ekran startowy i dopiąć ",
                    "podsumowanie przed pokazem.</p>",
                ),
            ),
            (
                "m-101-history-2",
                "Elena Rossi",
                "elena@northstar.example",
                "ER",
                "#d8a46d",
                31,
                concat!(
                    "<p>Zgoda. Dodałam poprawki do makiet i wrzuciłam wersję do wspólnego ",
                    "folderu. Czy możecie potwierdzić kierunek?</p>",
                ),
            ),
        ] {
            let received_at = (now - Duration::minutes(minutes))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            connection
                .execute(
                    concat!(
                        "INSERT OR IGNORE INTO messages (id,thread_id,sender,sender_email,",
                        "recipient,cc,initials,color,received_at,body_html,unread)
            ",
                        "         VALUES (?1,'m-101',?2,?3,'Alex Morgan <alex@northstar.",
                        "example>','Marek Zieliński <marek@northstar.example>',?4,?5,?6,?7,0)",
                    ),
                    params![id, sender, email, initials, color, received_at, body],
                )
                .map_err(|error| error.to_string())?;
        }
        connection
            .execute(
                concat!(
                    "UPDATE messages SET read_receipt_requested=1 ",
                    "WHERE thread_id='m-101' AND id LIKE 'legacy-%'",
                ),
                [],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn seed_calendar_metadata(connection: &Connection) -> Result<(), String> {
    connection
        .execute(
            concat!(
                "UPDATE events SET description='Przegląd postępów w projekcie Atlas. ",
                "Dołącz wcześniej, jeśli chcesz sprawdzić makiety.',
                 ",
                "organizer='Elena Rossi <elena@northstar.example>',
                 ",
                "attendees_json='[\"Alex Morgan\",\"Marek Zieliński\",\"Elena ",
                "Rossi\"]',
                 rsvp_status=CASE WHEN rsvp_status='' THEN ",
                "'needs-action' ELSE rsvp_status END,
                 ",
                "reminder_minutes=COALESCE(reminder_minutes,15)
             WHERE id=",
                "'ev-0' AND description=''",
            ),
            [],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            concat!(
                "UPDATE events SET description='Cotygodniowy warsztat zespołu. Termin ",
                "można zmienić w odpowiedzi do organizatora.',
                 ",
                "organizer='Marek Zieliński <marek@northstar.example>',
               ",
                "  attendees_json='[\"Alex Morgan\",\"Marek Zieliński\"]',
            ",
                "     rsvp_status=CASE WHEN rsvp_status='' THEN 'accepted' ELSE ",
                "rsvp_status END,
                 recurrence_rule=CASE WHEN ",
                "recurrence_rule='' THEN 'FREQ=WEEKLY;BYDAY=TU' ELSE recurrence_rule ",
                "END,
                 reminder_minutes=COALESCE(reminder_minutes,10)
 ",
                "            WHERE id='ev-2' AND description=''",
            ),
            [],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn rebuild_search_index(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(concat!(
            "DROP TABLE IF EXISTS thread_search;
             CREATE VIRTUAL TABLE ",
            "thread_search USING fts5(
                 id UNINDEXED, subject, ",
            "sender, preview, body, tokenize = 'unicode61'
             );
        ",
            "     INSERT INTO thread_search (id,subject,sender,preview,body)
      ",
            "       SELECT t.id,t.subject,t.sender,t.preview,
                    ",
            "COALESCE((SELECT group_concat(m.body_html, ' ') FROM messages m WHERE ",
            "m.thread_id=t.id),'')
             FROM threads t;",
        ))
        .map_err(|error| error.to_string())
}

fn seed_demo(connection: &Connection) -> Result<(), String> {
    let samples = [
        (
            "m-101",
            "Elena Rossi",
            "elena@northstar.example",
            "ER",
            "#d8a46d",
            "Re: Kierunek projektu Atlas — podsumowanie tygodnia",
            "Wrzuciłam finalne makiety i zebrałam komentarze z wczorajszego przeglądu…",
            concat!(
                "<p>Cześć Alex,</p><p>Wrzuciłam finalne makiety i zebrałam komentarze ",
                "z wczorajszego przeglądu. Najważniejsza zmiana to prostszy przepływ ",
                "tworzenia projektu — powinien dobrze zagrać na dzisiejszym pokazie.",
                "</p><p>W załączniku znajdziesz podsumowanie i dwa warianty ekranu ",
                "startowego. Daj znać, który wolisz.</p><p>Do zobaczenia,<br>Elena</p>",
            ),
            "inbox",
            1,
            1,
            1,
            1,
            "[\"Atlas-review.pdf\",\"Makiety-final.fig\"]",
            0,
            1,
            8,
        ),
        (
            "m-102",
            "Marek Zieliński",
            "marek@northstar.example",
            "MZ",
            "#7d96c9",
            "Notatki po rozmowie z klientem",
            "Ważny szczegół: zespół chce zobaczyć także wariant z trybem offline…",
            concat!(
                "<p>Cześć,</p><p>Ważny szczegół z rozmowy: zespół chce zobaczyć także ",
                "wariant z trybem offline. Dodałem to do agendy i przygotowałem krótką ",
                "listę pytań na warsztat.</p><p>Dołączam notatki — widzimy się o 14:30.",
                "</p><p>Marek</p>",
            ),
            "inbox",
            1,
            0,
            1,
            1,
            "[\"Warsztat-notatki.docx\"]",
            1,
            1,
            42,
        ),
        (
            "m-103",
            "Studio Rowan",
            "hello@studiorowan.example",
            "SR",
            "#c88375",
            "Inspiracje do nowej identyfikacji",
            "Zebraliśmy kilka kierunków kolorystycznych, które mogą pasować do marki…",
            concat!(
                "<p>Dzień dobry,</p><p>Zebraliśmy kilka kierunków kolorystycznych, ",
                "które mogą pasować do marki. W załączniku przesyłamy krótką ",
                "prezentację z trzema propozycjami.</p><p>Jeśli któryś kierunek jest ",
                "bliski temu, o czym rozmawialiśmy, rozwiniemy go przed piątkiem.",
                "</p><p>Pozdrawiamy,<br>Studio Rowan</p>",
            ),
            "inbox",
            1,
            1,
            0,
            0,
            "[\"Kierunki-kolorystyczne.pdf\"]",
            0,
            0,
            115,
        ),
        (
            "m-104",
            "Zespół People",
            "people@northstar.example",
            "P",
            "#8a78c7",
            "Grudniowe spotkanie zespołu 🎄",
            "W tym roku spotykamy się w czwartek, 18 grudnia, w sali na parterze…",
            concat!(
                "<p>Cześć wszystkim,</p><p>W tym roku spotykamy się w czwartek, 18 ",
                "grudnia, w sali na parterze. Zaczynamy o 17:00 — przekąski i ciepłe ",
                "napoje będą na miejscu.</p><p>Potwierdźcie proszę obecność do środy.",
                "</p><p>People</p>",
            ),
            "inbox",
            1,
            0,
            0,
            0,
            "[]",
            0,
            1,
            235,
        ),
        (
            "m-105",
            "Sara Kim",
            "sara@northstar.example",
            "SK",
            "#72a991",
            "Fwd: Plan na przyszły tydzień",
            "Podrzucam plan z moimi uwagami. Przesunęłam przegląd na wtorek…",
            concat!(
                "<p>Hej,</p><p>Podrzucam plan z moimi uwagami. Przesunęłam przegląd na ",
                "wtorek i dodałam blok na spokojną pracę w środę rano.</p><p>Pasuje Ci ",
                "taki układ?</p><p>Sara</p>",
            ),
            "inbox",
            1,
            1,
            1,
            0,
            "[]",
            0,
            0,
            360,
        ),
        (
            "m-106",
            "Notion",
            "updates@notion.example",
            "N",
            "#252525",
            "Twoje tygodniowe podsumowanie",
            "Masz 4 nowe aktualizacje w obszarze roboczym Northstar…",
            concat!(
                "<p>Masz 4 nowe aktualizacje w obszarze roboczym Northstar. Zespół ",
                "dodał komentarze do dokumentu „Atlas — brief”.</p><p>Otwórz aplikację,",
                " aby zobaczyć nowe aktywności.</p>",
            ),
            "inbox",
            1,
            0,
            0,
            0,
            "[]",
            0,
            1,
            610,
        ),
        (
            "m-107",
            "Piotr Lewandowski",
            "piotr@northstar.example",
            "PL",
            "#c789a3",
            "Dostęp do repozytorium i środowiska",
            "Przygotowałem nowe konto testowe i spisałem potrzebne adresy…",
            concat!(
                "<p>Cześć Alex,</p><p>Przygotowałem nowe konto testowe i spisałem ",
                "potrzebne adresy środowisk. Dane dostępowe podeślę osobnym kanałem.",
                "</p><p>Piotr</p>",
            ),
            "inbox",
            1,
            0,
            0,
            0,
            "[]",
            1,
            1,
            1080,
        ),
        (
            "m-108",
            "Anna Nowicka",
            "anna@northstar.example",
            "AN",
            "#d39362",
            "Materiały do prezentacji dla zarządu",
            "Slajdy są już gotowe. Zostawiłam dwa komentarze przy sekcji o metrykach…",
            concat!(
                "<p>Dzień dobry,</p><p>Slajdy są już gotowe. Zostawiłam dwa komentarze ",
                "przy sekcji o metrykach i dodałam aktualny harmonogram wdrożenia.",
                "</p><p>Możesz przejąć deck od teraz.</p><p>Anna</p>",
            ),
            "inbox",
            1,
            1,
            0,
            1,
            "[\"Board-deck.pptx\"]",
            0,
            0,
            1560,
        ),
        (
            "m-201",
            "Alex Morgan",
            "alex@northstar.example",
            "AM",
            "#5b7cfa",
            "Re: Propozycja terminu warsztatu",
            "Dzięki, wtorek o 10:00 pasuje całemu zespołowi…",
            "<p>Dzięki, wtorek o 10:00 pasuje całemu zespołowi.</p><p>Do usłyszenia!<br>Alex</p>",
            "sent",
            0,
            0,
            0,
            0,
            "[]",
            0,
            1,
            2880,
        ),
        (
            "m-301",
            "Marek Zieliński",
            "marek@northstar.example",
            "MZ",
            "#7d96c9",
            "Koncepcja archiwum dokumentów",
            "Odkładam ten wątek na później — wrócimy do niego po premierze…",
            concat!(
                "<p>Zgodnie z ustaleniami wracamy do tematu po premierze. ",
                "Wątek zostawiam w archiwum.</p>",
            ),
            "archive",
            0,
            0,
            0,
            0,
            "[]",
            0,
            1,
            8640,
        ),
        (
            "m-401",
            "Newslettery",
            "weekly@offers.example",
            "N",
            "#999999",
            "Zimowa oferta — ostatnie 24 godziny",
            "Otwórz, aby skorzystać ze specjalnej oferty…",
            "<p>To przykładowa wiadomość w folderze niechcianym.</p>",
            "junk",
            0,
            0,
            0,
            0,
            "[]",
            0,
            0,
            10080,
        ),
        (
            "m-501",
            "Elena Rossi",
            "elena@northstar.example",
            "ER",
            "#d8a46d",
            "Pomysł na krótką retrospektywę",
            "Cześć! Wrócę do tego po weekendzie…",
            "<p>Cześć Elena,</p><p>Brzmi dobrze. Wrócę z odpowiedzią po weekendzie.</p>",
            "drafts",
            0,
            0,
            0,
            0,
            "[]",
            0,
            1,
            12000,
        ),
    ];

    for (
        id,
        sender,
        email,
        initials,
        color,
        subject,
        preview,
        body,
        folder,
        _unread,
        _legacy_attachment,
        _has_file,
        _focused,
        attachments,
        flagged,
        _focused_again,
        minutes_ago,
    ) in samples
    {
        // Keep the mock focused/other split and unread badges intuitive even
        // while the seed tuple retains compatibility with the first draft.
        let unread = matches!(id, "m-101" | "m-102" | "m-103" | "m-105" | "m-108");
        let focused = !matches!(id, "m-103" | "m-105" | "m-108" | "m-401");
        let has_file = !serde_json::from_str::<Vec<String>>(attachments)
            .unwrap_or_default()
            .is_empty();
        let received = (Local::now() - Duration::minutes(minutes_ago))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let label = if minutes_ago < 60 {
            format!("{} min", minutes_ago)
        } else if minutes_ago < 1440 {
            (Local::now() - Duration::minutes(minutes_ago))
                .format("%-H:%M")
                .to_string()
        } else {
            (Local::now() - Duration::minutes(minutes_ago))
                .format("%-d %b")
                .to_string()
        };
        connection
            .execute(
                concat!(
                    "INSERT INTO threads (id,folder,sender,sender_email,initials,color,",
                    "subject,preview,body_html,received_at,time_label,unread,attachment,",
                    "attachments,flagged,focused)
                 VALUES (?1,?2,?3,?4,?5,",
                    "?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                ),
                rusqlite::params![
                    id,
                    folder,
                    sender,
                    email,
                    initials,
                    color,
                    subject,
                    preview,
                    body,
                    received,
                    label,
                    unread,
                    has_file,
                    attachments,
                    flagged,
                    focused
                ],
            )
            .map_err(|error| error.to_string())?;
        connection
            .execute(
                "INSERT INTO thread_search (id,subject,sender,preview) VALUES (?1,?2,?3,?4)",
                rusqlite::params![id, subject, sender, preview],
            )
            .map_err(|error| error.to_string())?;
    }

    let today = Local::now().date_naive();
    let events = [
        (
            "Atlas — przegląd projektu",
            0,
            10,
            30,
            60,
            "Duża sala",
            "#6e75dc",
        ),
        ("Lunch z zespołem", 0, 13, 0, 60, "Bistro Mokka", "#60a98b"),
        (
            "Warsztat: przepływ offline",
            1,
            9,
            30,
            90,
            "Pokój Atlas",
            "#e4a95c",
        ),
        ("Rozmowa z Eleną", 2, 11, 0, 30, "Google Meet", "#7b83df"),
        ("Blok pracy własnej", 3, 14, 0, 120, "", "#b882cc"),
        ("Demo dla klienta", 4, 10, 0, 45, "Duża sala", "#dc7a7a"),
        (
            "Podsumowanie tygodnia",
            5,
            15,
            0,
            45,
            "Pokój Atlas",
            "#64a4bf",
        ),
    ];
    for (index, (title, offset, hour, minute, duration, location, color)) in
        events.into_iter().enumerate()
    {
        let date = today + Duration::days(offset);
        let start = date
            .and_hms_opt(hour, minute, 0)
            .expect("valid demo event time");
        let end = start + Duration::minutes(duration);
        connection
            .execute(
                concat!(
                    "INSERT INTO events (id,title,starts_at,ends_at,location,color) ",
                    "VALUES (?1,?2,?3,?4,?5,?6)",
                ),
                rusqlite::params![
                    format!("ev-{index}"),
                    title,
                    start.format("%Y-%m-%dT%H:%M:%S").to_string(),
                    end.format("%Y-%m-%dT%H:%M:%S").to_string(),
                    location,
                    color
                ],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}
