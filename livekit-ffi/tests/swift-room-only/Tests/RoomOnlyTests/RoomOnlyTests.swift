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
        let cancel = FfiCancellation()
        cancel.cancel()
        await #expect(throws: FfiRoomError.Cancelled) {
            _ = try await connectRoom(url: Self.url, token: "unused", options: defaultRoomOptions(), tracks: [], cancel: cancel)
        }
    }

    @Test(.enabled(if: server)) func terminalWaits() async throws {
        let room = try await connect(name: "room-only-waits-\(UUID())").room
        let first = room.observe()
        let sibling = room.observe()
        // The first call returns at once: it is the start value.
        #expect(await first.next())
        let initial = room.info()
        #expect(initial.state == .connected)
        // Explicit cancellation is portable. Running outside an onCancel handler avoids
        // synchronously waking UniFFI while Swift holds its task cancellation lock.
        await Task.detached { first.cancel() }.value
        #expect(await first.next() == false)
        room.shutdown()
        await room.closed()
        #expect(room.info().state == .disconnected)
        #expect(initial.state == .connected, "A read value does not change")
        // A reader that did not read yet gets the end as one change, and then nothing.
        #expect(await sibling.next())
        #expect(await sibling.next() == false)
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
            let observer = participant.observe()
            let sibling = participant.observe()
            #expect(await observer.next())
            let historical = participant.info()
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
            // The two changes are one result.
            #expect(await observer.next())
            let changed = participant.info()
            #expect(changed.metadata == "second")
            #expect(historical.metadata != changed.metadata)
            await Task.detached { observer.cancel() }.value
            #expect(await observer.next() == false)
            #expect(await sibling.next())
            #expect(participant.info().metadata == "second")
            room.shutdown()
            await room.closed()
            // The end is one last change of each reader.
            for changes in [sibling, room.observe()] {
                #expect(await changes.next())
                #expect(await changes.next() == false)
            }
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
        let historical = publication.publication.values()
        let track = try #require(publication.publication.currentTrack())
        #expect(publication.participant.identity() == "core-publisher")
        #expect(publication.publication.isRemote())
        #expect(historical.desired == true)
        #expect(track.isRemote())
        #expect(track.values().name == "core source")
        try await publication.publication.setEnabled(enabled: false)
        try await publication.publication.setEnabled(enabled: true)
        while let event = await events.next() {
            if case .participantDisconnected = event { break }
        }
        #expect(publication.publication.isEnded())
        for changes in [publication.participant.observe(), publication.publication.observe(), track.observe()] {
            #expect(await changes.next())
            #expect(await changes.next() == false)
        }
        await #expect(throws: (any Error).self) {
            try await publication.publication.setEnabled(enabled: false)
        }
        room.shutdown()
        await room.closed()
        for await status in exited { #expect(status == 0) }
    }

    private func connect(name: String) async throws -> FfiRoomConnection {
        try await connectRoom(url: Self.url, token: token(name: name), options: defaultRoomOptions(), tracks: [], cancel: FfiCancellation())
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
        let wait = room.observe()
        let sibling = room.observe()
        _ = await (wait.next(), sibling.next())
        let pending = Task {
            try await cancellingNative({ wait.cancel() }) { await wait.next() }
        }
        if parkFirst { try await Task.sleep(for: .milliseconds(20)) }
        pending.cancel()
        await #expect(throws: CancellationError.self) { _ = try await pending.value }
        #expect(room.info().state == .connected)
        room.shutdown()
        #expect(await sibling.next())
        await room.closed()
        while await sibling.next() {}
        #expect(room.info().state == .disconnected)
    }
}
