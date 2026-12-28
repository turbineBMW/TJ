import Foundation
import Testing
@testable import TJCore

@Test func jsonReadsByNameAndRoundTrips() throws {
    let v = try JSON.parse(Data(#"{"a":1,"b":true,"c":[null,"x",1.5],"id":12345678901}"#.utf8))
    #expect(v["a"].int == 1 && v["b"].bool && v["c"].array[1].string == "x" && v["c"].array[2].double == 1.5)
    #expect(v["b"].int == nil && v["a"].bool == false, "numbers and booleans stay apart")
    #expect(v["id"].int == 12_345_678_901)
    #expect(v["missing"]["deeper"].isNull)
    #expect(try JSON.parse(v.data()) == v)
}

@Test func onlyTailscaleNamesArePaired() {
    #expect(PairLink.address(" https://Laptop.example.ts.net:8443/ ") == "laptop.example.ts.net:8443")
    #expect(PairLink.valid(address: "laptop.example.ts.net:8443"))
    for bad in ["laptop", "laptop.example.com", "laptop.example.ts.net.evil.com", "a.b.ts.net/x", "u@a.b.ts.net", ""] {
        #expect(!PairLink.valid(address: bad), "\(bad)")
        #expect(HostClient(address: bad, key: "k") == nil)
    }
    let link = PairLink(URL(string: "tj://pair?host=laptop.example.ts.net:8443&code=012345")!)
    #expect(link?.address == "laptop.example.ts.net:8443" && link?.code == "012345")
    #expect(PairLink(URL(string: "tj://pair?host=evil.com&code=012345")!) == nil)
    #expect(PairLink(URL(string: "tj://open?host=a.b.ts.net&code=012345")!) == nil)
}

private func reply(_ data: JSON, epoch: String = "e") -> JSON { ["epoch": .string(epoch), "data": data] }
private func projects(busy: Bool = false, event: JSON = nil) -> JSON {
    [["id": "p", "name": "TJ", "threads": [["id": "t", "title": "One", "agent": "Claude", "busy": .bool(busy), "event": event]]]]
}

@Test func snapshotsKeepWhatTheHostLeavesOut() throws {
    var h = HostState(address: "laptop.example.ts.net")
    #expect(!h.online && h.name == "laptop")
    let first = h.merge(reply(["tag": "1", "projects": projects(busy: true), "detail_tag": "d", "detail": ["rows": []]]), thread: "t")
    #expect(first)
    #expect(h.online && h.lively && h.thread("t")?.title == "One")
    let next = h.snapshotRequest(thread: "t")
    #expect(next["have"].string == "1" && next["have_detail"].string == "d")
    let second = h.merge(reply(["same": true, "detail_same": true, "tag": "1", "detail_tag": "d"]), thread: "t")
    #expect(!second)
    #expect(h.projects.count == 1 && h.detail("t") != nil)
    let saved = try JSONDecoder().decode(HostState.self, from: JSONEncoder().encode(h))
    #expect(saved.projects == h.projects && saved.detail("t") == h.detail("t"))
    #expect(!saved.online, "a saved state is stale until the computer answers")
    // A deleted thread's conversation goes.
    h.merge(reply(["same": true, "detail": nil, "detail_tag": "x"]), thread: "t")
    #expect(h.detail("t") == nil)
}

@Test func onlyTheLatestConversationsStay() {
    var h = HostState(address: "a.b.ts.net")
    for i in 0..<12 { h.merge(reply(["same": true, "detail_tag": "d", "detail": ["rows": []]]), thread: "\(i)") }
    #expect(h.detail("3") == nil && h.detail("4") != nil && h.detail("11") != nil)
}

@Test func alertsComeFromChanges() {
    var old = HostState(address: "laptop.b.ts.net")
    old.merge(reply(["projects": projects()]), thread: nil)
    var new = old
    new.merge(reply(["projects": projects(event: ["kind": "question", "key": "q"])]), thread: nil)
    #expect(HostAlert.between(old, new) == [HostAlert(id: "laptop.b.ts.net:t", thread: "t", title: "Question for you")])
    #expect(HostAlert.between(new, old).first?.title == nil, "an answered request's alert goes")
    var down = new
    down.fail("x", background: false)
    #expect(HostAlert.between(new, down).isEmpty, "one missed poll isn't an outage")
    down.fail("x", background: false)
    #expect(HostAlert.between(new, down).map(\.title) == ["Can't reach laptop"])
}

@Test func diffLinesAreNumbered() {
    let lines = DiffLine.parse("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -3,3 +3,3 @@ fn\n a\n-b\n+c\n\\ No newline at end of file\n")
    #expect(lines.map(\.kind) == [.header, .header, .header, .hunk, .context, .removed, .added, .header])
    #expect(lines[5].target?.side == "LEFT" && lines[5].target?.line == 4)
    #expect(lines[6].target?.side == "RIGHT" && lines[6].target?.line == 4)
    #expect(lines[3].target == nil)
}

@Test func markdownBlocks() {
    let text = """
        # Title
        Some *text*
        goes on

        - one
          more
          - [x] nested
        1. first
        > quoted

        | a | b |
        |---|---|
        | 1 | 2 |
        ---
        ```bash
        ls -la
        ```
        """
    #expect(MarkdownBlock.parse(text) == [
        .heading(1, "Title"), .paragraph("Some *text*\ngoes on"), .item(marker: "•", depth: 0, text: "one\nmore"),
        .item(marker: "☑", depth: 1, text: "nested"), .item(marker: "1.", depth: 0, text: "first"), .quote("quoted"),
        .table([["a", "b"], ["1", "2"]]), .rule, .code(language: "bash", text: "ls -la"),
    ])
    #expect(MarkdownBlock.parse("```\nstill streaming") == [.code(language: "", text: "still streaming")])
}

@Test func onlyOneLineCommandsGoToTheTerminal() {
    #expect(MarkdownBlock.command(language: "bash", text: "ls -la\n") == "ls -la")
    #expect(MarkdownBlock.command(language: "bash", text: "ls\nrm x") == nil, "a newline would run the first line")
    #expect(MarkdownBlock.command(language: "bash", text: "ls \u{1b}[A") == nil)
    #expect(MarkdownBlock.command(language: "rust", text: "ls") == nil)
}

@Test func formatting() {
    #expect(Format.duration(45) == "45s" && Format.duration(192) == "3m 12s" && Format.duration(3840) == "1h 4m")
    #expect(Format.duration(from: "2026-01-01T00:00:00Z", to: "2026-01-01T00:01:05Z") == "1m 5s")
    #expect(Format.duration(from: "", to: "") == nil)
    #expect(Format.label("CHANGES_REQUESTED") == "Changes requested")
}

/// Runs against a real headless TJ when `scripts/test-ios` starts one.
@Test(.enabled(if: ProcessInfo.processInfo.environment["TJ_TEST_URL"] != nil))
func realHost() async throws {
    let env = ProcessInfo.processInfo.environment
    let base = URL(string: env["TJ_TEST_URL"]!)!
    await #expect(throws: HostError.self) { try await HostClient(base: base, key: "bad").send(["op": "snapshot"]) }
    let key = try await HostClient(base: base, key: "").pair(code: env["TJ_TEST_CODE"]!)
    let client = HostClient(base: base, key: key)
    var h = HostState(address: "test.example.ts.net")
    h.merge(try await client.send(h.snapshotRequest(thread: nil)), thread: nil)
    #expect(h.online && !h.epoch.isEmpty)

    func write(_ body: JSON) async throws -> JSON {
        var body = body
        body["epoch"] = .string(h.epoch)
        body["id"] = .string(UUID().uuidString.lowercased())
        return try await client.send(body)["data"]
    }
    _ = try await write(["op": "add", "text": .string(env["TJ_TEST_REPO"]!)])
    h.merge(try await client.send(h.snapshotRequest(thread: nil)), thread: nil)
    let project = try #require(h.projects.last)
    let thread = try await write(["op": "new", "project": .string(project.id)])["thread"].string
    h.merge(try await client.send(h.snapshotRequest(thread: thread)), thread: thread)
    #expect(h.thread(thread) != nil && h.detail(thread)?["rows"] == [])
    let same = try await client.send(h.snapshotRequest(thread: thread))
    #expect(same["data"]["same"].bool && same["data"]["detail_same"].bool, "an unchanged poll is short")

    let diff = try await client.send(["op": "diff", "project": .string(project.id)])["data"]["items"].array
    let file = try #require(diff.first)
    #expect(file["title"].string.hasPrefix("sample.txt"))
    #expect(DiffLine.parse(file["body"].string).contains { $0.kind == .added && $0.text == "+test change" })

    _ = try await write(["op": "notes_on", "project": .string(project.id), "enabled": true])
    let book = try await write(["op": "note_add", "project": .string(project.id), "title": "From iOS", "body": "", "kind": "idea"])
    #expect(book["notes"].array.first?["title"].string == "From iOS")
    let shell = try await write(["op": "spawn", "project": .string(project.id)])
    #expect(!shell["target"].string.isEmpty)

    _ = try await write(["op": "send", "thread": .string(thread), "text": "Fixture question"])
    for _ in 0..<60 where h.detail(thread)?["request"].isNull != false {
        try await Task.sleep(for: .milliseconds(100))
        h.merge(try await client.send(h.snapshotRequest(thread: thread)), thread: thread)
    }
    let detail = try #require(h.detail(thread))
    #expect(h.thread(thread)?.event?.waiting == true)
    let questions = detail["request"]["input"]["questions"].array
    #expect(!questions.isEmpty)
    let answers = Dictionary(uniqueKeysWithValues: questions.map { ($0["question"].string, JSON.string("Other")) })
    _ = try await write([
        "op": "answer", "thread": .string(thread), "key": detail["pending"]["key"], "choice": "answer", "answers": .object(answers),
    ])
    h.merge(try await client.send(h.snapshotRequest(thread: thread)), thread: thread)
    #expect(h.detail(thread)?["request"].isNull == true)
}
