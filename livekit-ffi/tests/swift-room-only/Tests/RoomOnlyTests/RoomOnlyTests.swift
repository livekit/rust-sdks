// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import Foundation
import LiveKitFFI
import Testing

// This consumer owns no shadow Room model. Historical values below test snapshot ownership;
// each retained native handle remains independently observable after the room changes.
@Suite(.timeLimit(.minutes(1)))
struct RoomOnlyTests {
    static let server = ProcessInfo.processInfo.environment["ROOM_ONLY_SERVER"] == "1"
    static let url = ProcessInfo.processInfo.environment["LK_TEST_URL"] ?? "ws://127.0.0.1:19480"

    @Test func defaults() throws {
        let options = defaultRoomOptions()
        #expect(options.autoSubscribe)
        #expect(options.encryption == nil)
        #expect(try effectiveStreamPayloadBytes(value: 0) == 0)
    }

    // No room exists before the connection. The cancel object ends the connect.
    @Test func cancelBeforeConnect() async throws {
        let cancel = NativeStateWait()
        cancel.cancel()
        await #expect(throws: FfiRoomError.Cancelled) {
            _ = try await connectRoom(url: Self.url, token: "unused", options: defaultRoomOptions(), tracks: [], cancel: cancel)
        }
    }

    @Test(.enabled(if: server)) func terminalWaits() async throws {
        let room = try await connect(name: "room-only-waits-\(UUID())").room
        let first = NativeStateWait()
        let sibling = NativeStateWait()
        let initial = try #require(await first.roomDidChange(room: room, since: nil))
        #expect(initial.values.connection == .connected)
        // Explicit cancellation is portable. Running outside an onCancel handler avoids
        // synchronously waking UniFFI while Swift holds its task cancellation lock.
        await Task.detached { first.cancel() }.value
        #expect(await first.roomDidChange(room: room, since: initial.revision) == nil)
        room.shutdown()
        await room.closed()
        let terminal = room.observation()
        #expect(terminal.terminal)
        #expect(terminal.values.connection == .disconnected)
        #expect(initial.values.connection == .connected, "A historical value does not change")
        #expect(await sibling.roomDidChange(room: room, since: terminal.revision) == nil)
        await #expect(throws: FfiRoomError.Closed) { try await room.setName(name: "closed") }
    }

    @Test(.enabled(if: server), arguments: 0..<3)
    func realRoomStateOrderedEventsAndCleanup(round: Int) async throws {
        let name = "room-only-\(round)-\(UUID())"
        weak var released: FfiParticipant?
        do {
            let connection = try await connect(name: name)
            let room = connection.room
            let events = connection.events
            let participant = connection.state.localParticipant
            released = participant
            #expect(connection.state.room.name == name)
            #expect(participant.identity() == "direct")
            #expect(participant.isLocal())
            let observer = NativeStateWait()
            let sibling = NativeStateWait()
            let historical = participant.observation()
            try await room.setMetadata(metadata: "first")
            try await room.setMetadata(metadata: "second")
            var received: [String] = []
            while let event = await events.next() {
                if case let .participantMetadataChanged(value, _, metadata) = event,
                   value.identity() == "direct" {
                    received.append(metadata)
                    if metadata == "second" { break }
                }
            }
            #expect(received == ["first", "second"])
            let changed = try #require(await observer.participantDidChange(participant: participant, since: historical.revision))
            #expect(changed.values.metadata == "second")
            #expect(historical.values.metadata != changed.values.metadata)
            await Task.detached { observer.cancel() }.value
            #expect(await observer.participantDidChange(participant: participant, since: changed.revision) == nil)
            #expect(await sibling.participantDidChange(participant: participant, since: historical.revision)?.values.metadata == "second")
            room.shutdown()
            await room.closed()
            let terminal = participant.observation()
            #expect(terminal.terminal)
            #expect(await sibling.participantDidChange(participant: participant, since: terminal.revision) == nil)
            #expect(room.observation().terminal)
            // The events end with the room.
            while await events.next() != nil {}
        }
        #expect(released == nil)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["ROOM_ONLY_PEER"] != nil))
    func remotePublicationFromCorePeer() async throws {
        let name = "room-only-peer-\(UUID())"
        let process = Process()
        process.executableURL = URL(fileURLWithPath: try #require(ProcessInfo.processInfo.environment["ROOM_ONLY_PEER"]))
        process.arguments = [name]
        // One bounded process-exit signal joins the core fixture's explicit close before test completion.
        let exited = AsyncStream<Int32>(bufferingPolicy: .bufferingNewest(1)) { continuation in
            process.terminationHandler = { child in
                continuation.yield(child.terminationStatus)
                continuation.finish()
            }
        }
        let connection = try await connect(name: name)
        let room = connection.room
        let events = connection.events
        defer { if process.isRunning { process.terminate() }; events.cancel(); room.shutdown() }
        try process.run()
        var association: FfiPublication?
        while let event = await events.next() {
            if case let .trackSubscribed(publication, _) = event {
                association = publication
                break
            }
        }
        let publication = try #require(association)
        let historical = publication.publication.observation()
        let track = try #require(historical.track)
        #expect(publication.participant.identity() == "core-publisher")
        #expect(publication.publication.isRemote())
        #expect(historical.subscriptionStatus == .subscribed)
        #expect(track.isRemote())
        #expect(track.observation().values.name == "core source")
        try await room.setPublicationEnabled(publication: publication, enabled: false)
        try await room.setPublicationEnabled(publication: publication, enabled: true)
        while let event = await events.next() {
            if case .participantDisconnected = event { break }
        }
        #expect(publication.participant.observation().terminal)
        #expect(publication.publication.observation().terminal)
        #expect(track.observation().terminal)
        #expect(!historical.terminal)
        await #expect(throws: (any Error).self) {
            try await room.setPublicationEnabled(publication: publication, enabled: false)
        }
        room.shutdown()
        await room.closed()
        for await status in exited { #expect(status == 0) }
    }

    private func connect(name: String) async throws -> FfiRoomConnection {
        try await connectRoom(url: Self.url, token: token(name: name), options: defaultRoomOptions(), tracks: [], cancel: NativeStateWait())
    }

    private func token(name: String) throws -> String {
        try tokenGenerate(options: .init(videoGrants: .init(
            roomCreate: false, roomList: false, roomRecord: false, roomAdmin: false,
            roomJoin: true, room: name, destinationRoom: "", canPublish: true,
            canSubscribe: true, canPublishData: true, canPublishSources: [],
            canUpdateOwnMetadata: true, ingressAdmin: false, hidden: false,
            recorder: false, agent: false
        ), identity: "direct"), credentials: .init(key: "devkey", secret: "secret"))
    }
}

// Owns and joins one cancellation hop. NSLock protects only the task handle; native cancel
// executes in a detached task so it cannot wake UniFFI under Swift's cancellation lock.
private final class CancellationHop: @unchecked Sendable {
    private let lock = NSLock()
    private var task: Task<Void, Never>?
    func schedule(_ cancel: @escaping @Sendable () -> Void) -> Task<Void, Never> {
        lock.withLock {
            if let task { return task }
            let started = Task.detached { cancel() }
            task = started
            return started
        }
    }
}

private func cancellingNative<T>(_ cancel: @escaping @Sendable () -> Void,
                                 operation: () async throws -> T) async throws -> T {
    let hop = CancellationHop()
    do {
        let result = try await withTaskCancellationHandler(operation: operation, onCancel: {
            _ = hop.schedule(cancel)
        })
        try Task.checkCancellation()
        return result
    } catch {
        guard Task.isCancelled else { throw error }
        await hop.schedule(cancel).value
        throw CancellationError()
    }
}

extension RoomOnlyTests {
    @Test(.enabled(if: server), arguments: [false, true])
    func taskCancellationKeepsSiblingWaitAlive(parkFirst: Bool) async throws {
        let room = try await connect(name: "room-only-cancel-\(UUID())").room
        let wait = NativeStateWait()
        let sibling = NativeStateWait()
        let initial = room.observation()
        let pending = Task {
            try await cancellingNative({ wait.cancel() }) {
                await wait.roomDidChange(room: room, since: initial.revision)
            }
        }
        if parkFirst { try await Task.sleep(for: .milliseconds(20)) }
        pending.cancel()
        await #expect(throws: CancellationError.self) { _ = try await pending.value }
        #expect(room.observation().values.connection == .connected)
        room.shutdown()
        #expect(await sibling.roomDidChange(room: room, since: initial.revision) != nil)
        await room.closed()
        #expect(room.observation().terminal)
    }
}
