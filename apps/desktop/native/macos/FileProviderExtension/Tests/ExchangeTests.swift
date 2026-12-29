import Foundation

/// A value two queues touch.
private final class LockIsolated {
    private let lock = NSLock()
    private var stored: String?

    var value: String? {
        lock.lock()
        defer { lock.unlock() }
        return stored
    }

    func set(_ new: String) {
        lock.lock()
        stored = new
        lock.unlock()
    }
}

extension ProjectionTests {
    /// The extension's side of the exchange, against a real directory and a real `flock`.
    static func exchangeChecks() {
    func expect(_ ok: Bool, _ label: String) { check(label, ok) }

    let base = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let paths = ExchangePaths(dataDirectory: base)
    for dir in ["requests", "staging", "results"] {
        try! FileManager.default.createDirectory(
            at: paths.root.appendingPathComponent(dir), withIntermediateDirectories: true)
    }
    defer { try? FileManager.default.removeItem(at: base) }

    func holdLock() -> Int32 {
        FileManager.default.createFile(atPath: paths.lock, contents: nil)
        let descriptor = open(paths.lock, O_RDWR)
        expect(flock(descriptor, LOCK_EX) == 0, "the test takes the lock")
        return descriptor
    }

    func client(deadline: TimeInterval = 30) -> ExchangeClient {
        ExchangeClient(
            paths: paths, notification: "test.exchange", pollInterval: .milliseconds(5), deadline: deadline)
    }

    func requests() -> [String] {
        (try? FileManager.default.contentsOfDirectory(atPath: paths.root.appendingPathComponent("requests").path))
            ?? []
    }

    // Each check gets the exchange to itself (DBSYNC-126): one that fails must not fail the ones after it.
    // A fake host belongs to the check that started it. Once that check is over it stops searching, and the
    // check waits for every fake host to return, so none can reach into the next one. A host still stuck after
    // 10 s is reported, and the checks after it stop waiting.
    let generationLock = NSLock()
    var generation = 0
    let hosts = DispatchGroup()
    var hostsStuck = false
    func currentGeneration() -> Int {
        generationLock.lock()
        defer { generationLock.unlock() }
        return generation
    }
    /// Whether a fake host should stop working on `id`: the extension gave up on it, or its check is over.
    func givenUp(_ id: String, since mine: Int) -> Bool {
        currentGeneration() != mine || FileManager.default.fileExists(atPath: paths.cancelled(id).path)
    }
    /// Empties what a check leaves behind. The host's lock file stays: the test holds a lock on it.
    func reset() {
        for dir in ["requests", "staging", "results"] {
            let url = paths.root.appendingPathComponent(dir)
            for name in (try? FileManager.default.contentsOfDirectory(atPath: url.path)) ?? [] {
                try? FileManager.default.removeItem(at: url.appendingPathComponent(name))
            }
        }
    }

    func finish(_ start: (@escaping (ExchangeOutcome) -> Void) -> Void) -> ExchangeOutcome? {
        reset()
        defer {
            generationLock.lock()
            generation += 1
            generationLock.unlock()
            // One stuck host is reported once: waiting again would only repeat it on every later check.
            if !hostsStuck {
                hostsStuck = hosts.wait(timeout: .now() + 10) == .timedOut
                expect(!hostsStuck, "every fake host returns before the next check")
            }
        }
        let finished = DispatchSemaphore(value: 0)
        let box = NSLock()
        var got: ExchangeOutcome?
        start { outcome in
            box.lock()
            got = outcome
            box.unlock()
            finished.signal()
        }
        return finished.wait(timeout: .now() + 10) == .timedOut ? nil : got
    }

    /// Answers the first request that appears, as the host does: staged bytes first, then the result, unless
    /// the extension gave up on it meanwhile; the `.alive` mark goes last (`AnswerGuard::answer`). A host that
    /// `publishes: false` never answers, and leaves what it made for the next check's reset. `clearsAlive:
    /// false` leaves the mark to the extension, for a check of the extension's own cleanup. The exchange is
    /// emptied before the host starts, so it cannot take a request an earlier check left behind.
    func answerNextRequest(
        with body: String,
        staged: Bool = false,
        publishes: Bool = true,
        clearsAlive: Bool = true,
        inspect: @escaping (String) -> Void = { _ in },
        beforeResult: @escaping (String) -> Void = { _ in }
    ) {
        reset()
        let mine = currentGeneration()
        hosts.enter()
        DispatchQueue.global().async {
            defer { hosts.leave() }
            for _ in 0..<2000 {
                guard currentGeneration() == mine else { return }
                if let name = requests().first(where: { $0.hasSuffix(".json") }) {
                    let id = String(name.dropLast(".json".count))
                    let sent = (try? String(contentsOf: paths.request(id), encoding: .utf8)) ?? ""
                    inspect(sent)
                    try? FileManager.default.removeItem(at: paths.request(id))
                    if staged { try? Data("hi".utf8).write(to: paths.staged(id)) }
                    beforeResult(id)
                    // As the host does once it has sent them.
                    try? FileManager.default.removeItem(at: paths.outgoing(id))
                    guard publishes else { return }
                    if (try? FileManager.default.removeItem(at: paths.cancelled(id))) != nil {
                        try? FileManager.default.removeItem(at: paths.staged(id))
                    } else {
                        let temp = paths.root.appendingPathComponent("results/.\(id).tmp")
                        try? Data(body.utf8).write(to: temp)
                        try? FileManager.default.moveItem(at: temp, to: paths.result(id))
                    }
                    if clearsAlive { try? FileManager.default.removeItem(at: paths.alive(id)) }
                    return
                }
                usleep(1000)
            }
        }
    }

    // A host that never ran, then one that has gone: answered at once, and nothing is queued.
    expect(!hostIsRunning(lockPath: paths.lock), "no lock file: not running")
    let neverRan = finish { client().fetch(itemId: 1, isCancelled: { false }, done: $0) }
    expect(neverRan == .hostDown, "no lock file answers hostDown")
    FileManager.default.createFile(atPath: paths.lock, contents: nil)
    expect(!hostIsRunning(lockPath: paths.lock), "an unheld lock file: not running")
    let unheld = finish { client().fetch(itemId: 1, isCancelled: { false }, done: $0) }
    expect(unheld == .hostDown, "an unheld lock answers hostDown")
    expect(requests().isEmpty, "a host that is down gets no request")

    // A check takes nothing it does not give back: it can repeat under the host's lock.
    let lock = holdLock()
    expect(hostIsRunning(lockPath: paths.lock), "a held lock: running")
    expect(hostIsRunning(lockPath: paths.lock), "the check released what it took")

    // Each answer.
    let answers: [(String, ExchangeOutcome)] = [
        (#"{"version":1,"outcome":"offline"}"#, .offline),
        (#"{"version":1,"outcome":"auth"}"#, .auth),
        (#"{"version":1,"outcome":"refused"}"#, .refused),
        (#"{"version":1,"outcome":"retry"}"#, .retry),
        (#"{"version":9,"outcome":"ok","content_version":"x"}"#, .retry),
        (#"{"version":1,"outcome":"ok"}"#, .retry),
        (#"not json"#, .retry),
    ]
    for (body, expected) in answers {
        answerNextRequest(with: body)
        let outcome = finish { client().fetch(itemId: 2, isCancelled: { false }, done: $0) }
        expect(outcome == expected, "\(body) answers \(expected.logLabel)")
        let left = (try? FileManager.default.contentsOfDirectory(
            atPath: paths.root.appendingPathComponent("results").path)) ?? []
        expect(left.isEmpty, "\(body) leaves no result: \(left)")
    }

    // A file handed over.
    answerNextRequest(with: #"{"version":1,"outcome":"ok","content_version":"c1:abc"}"#, staged: true)
    let fetched = finish { client().fetch(itemId: 3, isCancelled: { false }, done: $0) }
    if case .staged(let url, let version)? = fetched {
        expect(version == Data("c1:abc".utf8), "the version is the host's")
        expect((try? Data(contentsOf: url)) == Data("hi".utf8), "the URL is the staged file")
        try? FileManager.default.removeItem(at: url)
    } else {
        expect(false, "ok answers staged")
    }
    let results = try? FileManager.default.contentsOfDirectory(
        atPath: paths.root.appendingPathComponent("results").path)
    expect(results == [], "the result file is consumed")

    // The deadline, with a host that holds the lock and never answers.
    let silent = finish { client(deadline: 0.05).fetch(itemId: 4, isCancelled: { false }, done: $0) }
    expect(silent == .retry, "a silent host answers retry at the deadline")
    expect(requests().isEmpty, "the deadline takes the request back")

    // Cancelled while waiting.
    let cancel = NSLock()
    var cancelled = false
    DispatchQueue.global().asyncAfter(deadline: .now() + 0.05) {
        cancel.lock()
        cancelled = true
        cancel.unlock()
    }
    let stopped = finish {
        client().fetch(
            itemId: 5,
            isCancelled: {
                cancel.lock()
                defer { cancel.unlock() }
                return cancelled
            },
            done: $0)
    }
    expect(stopped == .cancelled, "cancelling stops the wait")
    expect(requests().isEmpty, "cancelling takes the request back")

    // Cancelled with the bytes already there: they are not left in staging. The hook plays the host between the
    // extension's two reads, so the read that follows always finds the result after the cancel; a fake host on
    // its own thread lost that order under load (DBSYNC-126). The host has a window of its own: a cancel that
    // lands between its marker check and its publish leaves the bytes, the result and the marker to the sweep
    // (`STALE_AFTER` in file_provider_exchange.rs). That is accepted, and not what this checks.
    cancelled = false
    let cancelPublished = LockIsolated()
    let cancelClient = ExchangeClient(
        paths: paths, notification: "test.exchange", pollInterval: .milliseconds(5), deadline: 30,
        betweenReads: { id in
            guard cancelPublished.value == nil else { return }
            cancelPublished.set(id)
            try? FileManager.default.removeItem(at: paths.request(id))
            try? Data("hi".utf8).write(to: paths.staged(id))
            let temp = paths.root.appendingPathComponent("results/.\(id).tmp")
            try? Data(#"{"version":1,"outcome":"ok","content_version":"c1:abc"}"#.utf8).write(to: temp)
            try? FileManager.default.moveItem(at: temp, to: paths.result(id))
            cancel.lock()
            cancelled = true
            cancel.unlock()
        })
    let racing = finish {
        cancelClient.fetch(
            itemId: 6,
            isCancelled: {
                cancel.lock()
                defer { cancel.unlock() }
                return cancelled
            },
            done: $0)
    }
    expect(cancelPublished.value != nil, "the hook published before the cancel")
    expect(racing == .cancelled, "a cancelled fetch hands nothing over")
    let staging = try? FileManager.default.contentsOfDirectory(
        atPath: paths.root.appendingPathComponent("staging").path)
    expect(staging == [], "a cancelled fetch leaves nothing in staging")

    // A request the host took and then is given up on: the host finds a marker.
    let takenId = LockIsolated()
    answerNextRequest(with: "", staged: false, publishes: false, beforeResult: { takenId.set($0) })
    let late = finish { client(deadline: 0.5).fetch(itemId: 8, isCancelled: { false }, done: $0) }
    expect(late == .retry, "a deadline after the host took the request answers retry")
    let marked = takenId.value.map { FileManager.default.fileExists(atPath: paths.cancelled($0).path) } ?? false
    expect(marked, "the host is told it was given up on")

    // A write the host keeps touching outlives the deadline: a long upload is not given up on.
    // The touches must last longer than the deadline, or the check passes without them; the time it took says
    // they did. The host leaves the mark, so clearing it is the extension's doing.
    let slowId = LockIsolated()
    let slowGeneration = currentGeneration()
    answerNextRequest(
        with: #"{"version":1,"outcome":"written","item_id":11}"#, clearsAlive: false,
        beforeResult: { id in
            slowId.set(id)
            for _ in 0..<12 {
                guard !givenUp(id, since: slowGeneration) else { break }
                FileManager.default.createFile(atPath: paths.alive(id).path, contents: nil)
                try? FileManager.default.setAttributes(
                    [.modificationDate: Date()], ofItemAtPath: paths.alive(id).path)
                usleep(100_000)
            }
        })
    let slowStart = DispatchTime.now()
    let slow = finish { client(deadline: 0.5).fetch(itemId: 11, isCancelled: { false }, done: $0) }
    let slowTook = Double(DispatchTime.now().uptimeNanoseconds - slowStart.uptimeNanoseconds) / 1e9
    expect(slow == .written(itemId: 11), "a write still moving at the deadline gets its answer")
    expect(slowTook > 0.5, "and it outlived the deadline: \(slowTook) s")
    let slowAlive = slowId.value.map { FileManager.default.fileExists(atPath: paths.alive($0).path) } ?? true
    expect(!slowAlive, "the answer clears the alive mark")

    // A sleep moves the wall clock past every mark's date while the extension's timer stands still. A mark an
    // hour in the past looks the same, so only its changes may count: the date is never read as a time.
    let jumpedGeneration = currentGeneration()
    answerNextRequest(with: #"{"version":1,"outcome":"written","item_id":13}"#, beforeResult: { id in
        let base = Date().addingTimeInterval(-3600)
        func date(_ path: String, _ tick: Int) {
            try? FileManager.default.setAttributes(
                [.modificationDate: base.addingTimeInterval(TimeInterval(tick))], ofItemAtPath: path)
        }
        // Dated before it takes the name, so no poll sees it with the date of its creation.
        let first = paths.root.appendingPathComponent("staging/.\(id).alive").path
        FileManager.default.createFile(atPath: first, contents: nil)
        date(first, 0)
        try? FileManager.default.moveItem(atPath: first, toPath: paths.alive(id).path)
        for tick in 1...12 {
            guard !givenUp(id, since: jumpedGeneration) else { break }
            usleep(100_000)
            date(paths.alive(id).path, tick)
        }
    })
    let jumpedStart = DispatchTime.now()
    let jumped = finish { client(deadline: 0.5).fetch(itemId: 13, isCancelled: { false }, done: $0) }
    let jumpedTook = Double(DispatchTime.now().uptimeNanoseconds - jumpedStart.uptimeNanoseconds) / 1e9
    expect(jumped == .written(itemId: 13), "a mark that changes keeps a write alive whatever its date")
    expect(jumpedTook > 0.5, "and it outlived the deadline: \(jumpedTook) s")

    // A mark that is there and never changes is no sign of life: a hung host is still given up on.
    let frozenId = LockIsolated()
    answerNextRequest(with: "", publishes: false, beforeResult: { id in
        frozenId.set(id)
        FileManager.default.createFile(atPath: paths.alive(id).path, contents: nil)
    })
    let frozenStart = DispatchTime.now()
    let frozen = finish { client(deadline: 0.3).fetch(itemId: 14, isCancelled: { false }, done: $0) }
    let frozenTook = Double(DispatchTime.now().uptimeNanoseconds - frozenStart.uptimeNanoseconds) / 1e9
    expect(frozen == .retry, "a mark that never changes answers retry")
    expect(frozenTook >= 0.3 && frozenTook < 3, "and at about the deadline: \(frozenTook) s")
    let frozenMarked = frozenId.value.map { FileManager.default.fileExists(atPath: paths.cancelled($0).path) } ?? false
    expect(frozenMarked, "a host with a frozen mark is told it was given up on")
    let frozenAlive = frozenId.value.map { FileManager.default.fileExists(atPath: paths.alive($0).path) } ?? true
    expect(!frozenAlive, "giving up clears the alive mark")

    // A host that touches the mark until it publishes, then publishes and clears the mark between the
    // extension's two reads: the write landed, so it gets its answer. The touches restart the deadline on
    // every poll, so this does not guard the read order; the expired-deadline check below does (DBSYNC-125).
    // Polls run one after another, so `firstPoll` needs no lock.
    var firstPoll: Date?
    let racePublished = LockIsolated()
    let betweenClient = ExchangeClient(
        paths: paths, notification: "test.exchange", pollInterval: .milliseconds(5), deadline: 0.1,
        betweenReads: { id in
            guard racePublished.value == nil else { return }
            let first = firstPoll ?? Date()
            firstPoll = first
            if Date() < first.addingTimeInterval(0.15) {
                FileManager.default.createFile(atPath: paths.alive(id).path, contents: nil)
                try? FileManager.default.setAttributes(
                    [.modificationDate: Date()], ofItemAtPath: paths.alive(id).path)
                return
            }
            racePublished.set(id)
            let temp = paths.root.appendingPathComponent("results/.\(id).tmp")
            try? Data(#"{"version":1,"outcome":"written","item_id":12}"#.utf8).write(to: temp)
            try? FileManager.default.moveItem(at: temp, to: paths.result(id))
            try? FileManager.default.removeItem(at: paths.alive(id))
        })
    let raceId = LockIsolated()
    answerNextRequest(with: "", publishes: false, beforeResult: { raceId.set($0) })
    let raced = finish { betweenClient.fetch(itemId: 12, isCancelled: { false }, done: $0) }
    expect(racePublished.value != nil, "the hook published after touching the mark")
    expect(raced == .written(itemId: 12), "a result published between the reads is the answer")
    let racedMarked = raceId.value.map { FileManager.default.fileExists(atPath: paths.cancelled($0).path) } ?? true
    expect(!racedMarked, "a write that landed between the reads is not given up on")

    // The same order with the deadline already run out, which the check above no longer reaches: its touches
    // carry the deadline past the publishing poll. Here there is no mark to restart it.
    let expiredPublished = LockIsolated()
    let expiredClient = ExchangeClient(
        paths: paths, notification: "test.exchange", pollInterval: .milliseconds(5), deadline: 0.1,
        betweenReads: { id in
            guard expiredPublished.value == nil else { return }
            expiredPublished.set(id)
            usleep(150_000)
            let temp = paths.root.appendingPathComponent("results/.\(id).tmp")
            try? Data(#"{"version":1,"outcome":"written","item_id":15}"#.utf8).write(to: temp)
            try? FileManager.default.moveItem(at: temp, to: paths.result(id))
        })
    answerNextRequest(with: "", publishes: false)
    let expired = finish { expiredClient.fetch(itemId: 15, isCancelled: { false }, done: $0) }
    expect(expired == .written(itemId: 15), "a result published between the reads beats an expired deadline")

    // The other side of that order: a touch that lands after a poll read the mark is too late for that poll.
    // Reading the mark after the result would let it restart the deadline, undoing the read order the
    // DBSYNC-125 fix relies on; the hook cannot sit between those two reads, so this checks it from here. The first call outlasts
    // the deadline, so the poll gives up whatever the load. Polls run one after another: no lock.
    var lateTouchCalls = 0
    let lateTouchClient = ExchangeClient(
        paths: paths, notification: "test.exchange", pollInterval: .milliseconds(5), deadline: 0.1,
        betweenReads: { id in
            lateTouchCalls += 1
            if lateTouchCalls == 1 { usleep(150_000) }
            if lateTouchCalls < 10 {
                FileManager.default.createFile(atPath: paths.alive(id).path, contents: nil)
                try? FileManager.default.setAttributes(
                    [.modificationDate: Date().addingTimeInterval(TimeInterval(lateTouchCalls))],
                    ofItemAtPath: paths.alive(id).path)
                return
            }
            let temp = paths.root.appendingPathComponent("results/.\(id).tmp")
            try? Data(#"{"version":1,"outcome":"written","item_id":16}"#.utf8).write(to: temp)
            try? FileManager.default.moveItem(at: temp, to: paths.result(id))
        })
    let lateTouch = finish { lateTouchClient.fetch(itemId: 16, isCancelled: { false }, done: $0) }
    expect(lateTouch == .retry, "a touch after the mark was read is too late for that poll")
    expect(lateTouchCalls == 1, "and that poll gives up: \(lateTouchCalls) calls")

    // A request not yet taken leaves no marker.
    _ = finish { client(deadline: 0.05).fetch(itemId: 9, isCancelled: { false }, done: $0) }
    expect(requests().isEmpty, "a request taken back needs no marker")

    // The request itself, in the shape the host parses.
    let shape = NSLock()
    var sent: String?
    answerNextRequest(with: #"{"version":1,"outcome":"retry"}"#, inspect: { body in
        shape.lock()
        sent = body
        shape.unlock()
    })
    _ = finish { client().fetch(itemId: 7, isCancelled: { false }, done: $0) }
    shape.lock()
    expect(sent == #"{"item_id":7,"op":"fetch","version":1,"viewer":false}"#, "the request is what the host parses")
    shape.unlock()
    answerNextRequest(with: #"{"version":1,"outcome":"retry"}"#, inspect: { body in
        shape.lock()
        sent = body
        shape.unlock()
    })
    _ = finish { client().fetch(itemId: 7, viewer: true, isCancelled: { false }, done: $0) }
    shape.lock()
    expect(sent == #"{"item_id":7,"op":"fetch","version":1,"viewer":true}"#, "a double click is what the host's test parses")
    shape.unlock()
    // DBSYNC-122: a folder delete with the anchor the system confirmed, and one without.
    answerNextRequest(with: #"{"version":1,"outcome":"retry"}"#, inspect: { body in
        shape.lock()
        sent = body
        shape.unlock()
    })
    _ = finish {
        client().delete(
            itemId: 7, baseVersion: Data(), seen: ProjectionAnchor(generation: 42, seq: 9),
            isCancelled: { false }, done: $0)
    }
    shape.lock()
    expect(sent == #"{"base_version":"","item_id":7,"op":"delete","seen":{"generation":42,"seq":9},"version":1}"#,
           "a folder delete carries what the host's test parses")
    shape.unlock()
    answerNextRequest(with: #"{"version":1,"outcome":"retry"}"#, inspect: { body in
        shape.lock()
        sent = body
        shape.unlock()
    })
    _ = finish { client().delete(itemId: 7, baseVersion: Data(), isCancelled: { false }, done: $0) }
    shape.lock()
    expect(sent == #"{"base_version":"","item_id":7,"op":"delete","version":1}"#, "no anchor, no field")
    shape.unlock()

    // A create: the bytes go to staging before the request, and the answer names the row.
    let source = base.appendingPathComponent("source.txt")
    try? Data("new".utf8).write(to: source)
    var created: String?
    var outgoingBytes: Data?
    answerNextRequest(
        with: #"{"version":1,"outcome":"written","item_id":42}"#,
        inspect: { body in
            shape.lock()
            created = body
            shape.unlock()
        },
        beforeResult: { id in
            shape.lock()
            outgoingBytes = try? Data(contentsOf: paths.outgoing(id))
            shape.unlock()
        })
    let written = finish {
        client().create(
            parentItem: 3, name: "ñ \"a\"/b.txt", folder: false, contents: source, isCancelled: { false }, done: $0)
    }
    expect(written == .written(itemId: 42), "a create answers with the row")
    shape.lock()
    expect(
        created == #"{"folder":false,"name":"ñ \"a\"/b.txt","op":"create","parent_item":3,"version":1}"#,
        "a create is what the host parses, with the name escaped")
    expect(outgoingBytes == Data("new".utf8), "the bytes are in staging when the request appears")
    shape.unlock()
    answerNextRequest(with: #"{"version":1,"outcome":"collision"}"#)
    let taken = finish {
        client().create(parentItem: 3, name: "x", folder: true, contents: nil, isCancelled: { false }, done: $0)
    }
    expect(taken == .collision, "a taken name answers collision")

    // A modify and a delete, in the shapes the host parses, and their answers.
    var modified: String?
    answerNextRequest(with: #"{"version":1,"outcome":"conflict","item_id":5}"#, inspect: { body in
        shape.lock()
        modified = body
        shape.unlock()
    })
    let edited = finish {
        client().modify(
            itemId: 5, baseVersion: Data("c1:base".utf8), newPlace: (parent: 2, name: "b.txt"), contents: source,
            isCancelled: { false }, done: $0)
    }
    expect(edited == .conflict(itemId: 5), "a stale edit answers conflict")
    shape.lock()
    expect(
        modified
            == #"{"base_version":"c1:base","content":true,"item_id":5,"new_name":"b.txt","new_parent":2,"op":"modify","version":1}"#,
        "a modify is what the host parses: \(modified ?? "nil")")
    shape.unlock()
    var deleting: String?
    answerNextRequest(with: #"{"version":1,"outcome":"deletion_rejected"}"#, inspect: { body in
        shape.lock()
        deleting = body
        shape.unlock()
    })
    let rejected = finish {
        client().delete(itemId: 6, baseVersion: Data("c1:x".utf8), isCancelled: { false }, done: $0)
    }
    expect(rejected == .deletionRejected, "a delete Dropbox would lose an edit to is rejected")
    shape.lock()
    expect(
        deleting == #"{"base_version":"c1:x","item_id":6,"op":"delete","version":1}"#,
        "a delete is what the host parses: \(deleting ?? "nil")")
    shape.unlock()
    answerNextRequest(with: #"{"version":1,"outcome":"deleted"}"#)
    let deletedOutcome = finish {
        client().delete(itemId: 6, baseVersion: Data("c1:x".utf8), isCancelled: { false }, done: $0)
    }
    expect(deletedOutcome == .deleted, "a delete answers deleted")
    answerNextRequest(with: #"{"version":1,"outcome":"gone"}"#)
    let goneOutcome = finish {
        client().modify(
            itemId: 5, baseVersion: Data("c1:base".utf8), newPlace: nil, contents: source,
            isCancelled: { false }, done: $0)
    }
    expect(goneOutcome == .gone, "an edit of something deleted on Dropbox answers gone")
    answerNextRequest(with: #"{"version":1,"outcome":"gone_parent"}"#)
    let goneParent = finish {
        client().modify(
            itemId: 5, baseVersion: Data("c1:base".utf8), newPlace: (parent: 9, name: "a"), contents: nil,
            isCancelled: { false }, done: $0)
    }
    expect(goneParent == .goneParent, "a move into a folder deleted on Dropbox names the folder")

    // Make Available Offline and Make Online-Only (#237).
    for (pinned, op) in [(true, "pin"), (false, "unpin")] {
        var pinning: String?
        answerNextRequest(with: #"{"version":1,"outcome":"done"}"#, inspect: { sent in
            shape.lock()
            pinning = sent
            shape.unlock()
        })
        let pinOutcome = finish {
            client().pin(itemId: 8, pinned: pinned, root: "/r", isCancelled: { false }, done: $0)
        }
        expect(pinOutcome == .done, "\(op) answers done")
        let expected = pinned
            ? #"{"item_id":8,"op":"pin","root":"/r","version":1}"#
            : #"{"item_id":8,"op":"unpin","version":1}"#
        shape.lock()
        expect(pinning == expected, "\(op) is what the host parses: \(pinning ?? "nil")")
        shape.unlock()
    }
    expect(OfflineAction.pins(OfflineAction.makeOffline) == true, "make offline pins")
    expect(OfflineAction.pins(OfflineAction.makeOnlineOnly) == false, "make online-only unpins")
    expect(OfflineAction.pins("com.example.other") == nil, "another action is not ours")

    // A create given up on before the host took it leaves no bytes behind.
    _ = finish {
        client(deadline: 0.05).create(
            parentItem: 3, name: "y", folder: false, contents: source, isCancelled: { false }, done: $0)
    }
    let leftovers = (try? FileManager.default.contentsOfDirectory(
        atPath: paths.root.appendingPathComponent("staging").path)) ?? []
    expect(leftovers.isEmpty, "a create taken back takes its bytes back: \(leftovers)")

    // The handover.
    let row = ProjectionTests.row(1)
    var current = row
    current.contentVersion = Data("c1:new".utf8)
    expect(
        rowToHandOver(stagedVersion: Data("c1:new".utf8), presence: .live(current)) == current,
        "the staged version of a live row is handed over")
    expect(
        rowToHandOver(stagedVersion: Data("c1:old".utf8), presence: .live(current)) == nil,
        "a row that moved on is not")
    expect(rowToHandOver(stagedVersion: row.contentVersion, presence: .notLive) == nil, "nor a row that went")
    expect(rowToHandOver(stagedVersion: row.contentVersion, presence: .unknown) == nil, "nor an unknown one")

    // The host dies during the wait: the wait ends, and the request goes.
    let died = finish { done in
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.05) { close(lock) }
        client().fetch(itemId: 7, isCancelled: { false }, done: done)
    }
    expect(died == .hostDown, "a host that dies during the wait answers hostDown")
    expect(requests().isEmpty, "a host that died leaves no request")
}
}
