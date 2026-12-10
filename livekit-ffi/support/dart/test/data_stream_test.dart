import 'package:livekit_ffi/livekit_ffi.dart';
import 'package:test/test.dart';

/// No remote participants: the manager falls back to the legacy framing.
class _Registry implements RemoteParticipantRegistryDelegate {
  @override
  int remoteClientProtocol(String identity) => 0;

  @override
  List<ClientCapability> remoteCapabilities(String identity) => [];

  @override
  List<String> remoteIdentities() => [];
}

/// Walks the path livekit_client takes when a `Room` is created and a text is
/// sent: a callback interface handle goes in, object handles come out, and
/// sends and batches are Rust futures. Every one of those calls passes a UniFFI
/// handle, which is 64-bit on every target, so on a 32-bit target this fails
/// if the bindings declare handles pointer-sized.
void main() {
  group('polled outgoing data streams', () {
    late PolledOutgoingDataStreamManager polled;

    setUp(() {
      polled = polledOutgoingDataStreamManager(registry: _Registry());
    });

    tearDown(() {
      polled.packets.dispose();
      polled.manager.dispose();
    });

    test('a text send resolves once its batch is acknowledged', () async {
      final sent = polled.manager.sendText(
        text: 'hello',
        options: StreamTextOptions(topic: 'test', attributes: {}),
      );
      final batch = await polled.packets.nextBatch();
      expect(batch, isNotNull);
      expect(batch!.packets, isNotEmpty);
      batch.ack.complete();
      batch.ack.dispose();
      final info = await sent;
      expect(info.topic, 'test');
    });

    test('closing the queue ends a pending nextBatch', () async {
      final next = polled.packets.nextBatch();
      polled.packets.close();
      expect(await next, isNull);
    });
  });
}
