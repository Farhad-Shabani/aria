import XCTest

@testable import Aria

@MainActor
final class StatusSequenceTests: XCTestCase {
    private typealias Events = StatusEvents

    func testUndoReplacesOnlyItsCancellationAndGetsItsOwnExpiry() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 7))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.clock.advance(by: 0.6)
        status.receive(Events.dictation(.undone, recording: 6))
        XCTAssertEqual(status.shown?.label, "canceled")
        XCTAssertEqual(status.announcements, [])

        status.receive(Events.dictation(.undone, recording: 7))
        status.clock.advance(by: 0.4)
        XCTAssertEqual(status.shown?.label, "undone")
        XCTAssertEqual(status.shown?.state.tint, OverlayStyle.doneTint)
        XCTAssertEqual(status.announcements, ["undone"])
        status.clock.advance(by: 1)
        XCTAssertNil(status.shown)
        status.receive(Events.dictation(.undoRefused, recording: 7))
        XCTAssertNil(status.shown)
    }

    func testUndoRefusedCanArriveAfterCanceledFades() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.clock.advance(by: 0.9)
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.announcements, [])

        status.receive(Events.dictation(.undoRefused))
        XCTAssertEqual(status.shown?.label, "couldn’t undo")
        XCTAssertEqual(status.shown?.state.tint, OverlayStyle.quietTint)
        XCTAssertEqual(status.announcements, ["couldn’t undo"])
        status.clock.advance(by: 2.1)
        XCTAssertNil(status.shown)
    }

    func testUndoCannotReplaceANewerPressOrSurviveAStreamReset() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.receive(Events.dictation(.recording, recording: 2))
        status.receive(Events.dictation(.undone))
        status.receive(Events.dictation(.undoRefused, recording: 2))
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))

        status.receive(Events.dictation(.cancelled, recording: 0))
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        status.receive(Events.dictation(.undone, recording: 2))
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.announcements, [])
    }

    func testUndoLeavesAnUnrelatedNoticeAndItsExpiryAlone() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.refuse(prompt: "Polish")
        status.clock.advance(by: 4)
        status.receive(Events.dictation(.undone))
        XCTAssertEqual(status.shown?.label, "Polish · file unavailable")
        status.clock.advance(by: 1.1)
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.announcements, [])
    }

    func testAskPreparationHandsOffToTheRecordingAndKeepsItsOutcome() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        XCTAssertEqual(status.shown?.label, "starting ask")
        XCTAssertEqual(status.shown?.state.tint, OverlayStyle.workingTint)
        status.receive(Events.dictation(.recording))
        XCTAssertEqual(status.shown?.state, .recording(since: status.clock.now))
        status.receive(Events.dictation(.cancelled))
        status.controller.askFeedback(.ended)
        XCTAssertEqual(status.shown?.state, .cancelled)
    }

    func testAnAskThatNeverRecordsRevealsTheWorkingChatAgain() {
        let status = StatusHarness()
        status.receive(Events.chat(.working, ticket: 1))
        status.controller.askFeedback(.preparing)
        status.controller.askFeedback(.ended)
        XCTAssertEqual(status.shown?.label, "thinking")
    }

    func testTheRecordingCallTakesOverWhenTheStreamMissesTheAsk() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        status.controller.askFeedback(.recording(5))
        XCTAssertEqual(status.shown?.state, .recording(since: status.clock.now))
        XCTAssertEqual(status.shown?.glows, true)
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        XCTAssertEqual(status.shown?.glows, true)
        status.controller.askFeedback(.ended)
        XCTAssertNil(status.shown)
    }

    func testTheCallAndStreamShareOneAskRecordingAcrossDisconnects() {
        for callFirst in [true, false] {
            let status = StatusHarness()
            status.controller.askFeedback(.preparing)
            let start = status.clock.now
            let opening = Events.dictation(.recording, recording: 5) { $0.route = .transcriptOnly }
            if callFirst {
                status.controller.askFeedback(.recording(5))
                status.clock.advance(by: 1)
                status.receive(opening)
            } else {
                status.receive(opening)
                status.clock.advance(by: 1)
                status.controller.askFeedback(.recording(5))
            }
            XCTAssertEqual(status.shown?.state, .recording(since: start))
            XCTAssertEqual(status.shown?.glows, true)

            status.receive(nil as Aria_Daemon_V1_DictationEvent?)
            XCTAssertEqual(status.controller.live, .recording(since: start))
            XCTAssertEqual(status.shown?.glows, true)
            status.controller.askFeedback(.ended)
            XCTAssertNil(status.shown)
        }
    }

    func testTheStreamCanDisconnectBeforeTheCallNamesTheRecording() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        let start = status.clock.now
        status.receive(Events.dictation(.recording, recording: 5) { $0.route = .transcriptOnly })
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        XCTAssertEqual(status.controller.live, .recording(since: start))

        status.clock.advance(by: 1)
        status.controller.askFeedback(.recording(5))
        XCTAssertEqual(status.shown?.state, .recording(since: start))
        XCTAssertEqual(status.shown?.glows, true)
        status.controller.askFeedback(.failed(.unavailable))
        XCTAssertEqual(status.shown?.label, "background service off")
    }

    func testANewDaemonCanReuseTheActiveAsksRecordingID() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.controller.askFeedback(.recording(5))
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        status.clock.advance(by: 1)
        status.receive(Events.dictation(.recording, recording: 5) { $0.route = .deliver })
        status.controller.askFeedback(.ended)
        XCTAssertEqual(status.shown?.state, .recording(since: status.clock.now))
        XCTAssertEqual(status.shown?.glows, false)
        status.receive(Events.delivered(recording: 0, outcome: .inserted, words: 3))
        XCTAssertEqual(status.shown?.state, .delivered(.inserted, words: 3))
    }

    func testALateCallCannotTakeOverANewerRecording() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.receive(Events.dictation(.recording, recording: 5))
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        status.clock.advance(by: 1)
        status.receive(Events.dictation(.recording, recording: 5))
        status.controller.askFeedback(.recording(5))
        status.controller.askFeedback(.failed(.unavailable))
        XCTAssertEqual(status.shown?.state, .recording(since: status.clock.now))
        XCTAssertEqual(status.shown?.glows, false)
    }

    func testAnUnrelatedRecordingNeverBelongsToTheShortcut() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.receive(Events.dictation(.recording, recording: 7) { $0.route = .transcriptOnly })
        let recording = status.shown
        status.controller.askFeedback(.recording(5))
        XCTAssertEqual(status.shown, recording)
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        XCTAssertNil(status.shown)
    }

    func testReconnectingMidAskKeepsTheTranscriptOutOfTheDeliveryPill() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.controller.askFeedback(.recording(5))
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        status.receive(Events.dictation(.transcribing, recording: 5))
        XCTAssertEqual(status.shown?.glows, true)
        status.receive(Events.delivered(recording: 5, outcome: .inserted, words: 3))
        XCTAssertNil(status.shown)
    }

    func testALateAskRecordingIDDoesNotReplaceTranscription() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.transcribing))
        status.controller.askFeedback(.recording(1))
        status.controller.askFeedback(.ended)
        XCTAssertEqual(status.shown?.state, .transcribing)
        XCTAssertEqual(status.shown?.glows, true)
    }

    func testALateAskRecordingIDKeepsTheCancellationAndItsExpiry() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.clock.advance(by: 0.6)
        status.controller.askFeedback(.recording(1))
        status.controller.askFeedback(.ended)
        XCTAssertEqual(status.shown?.state, .cancelled)
        status.clock.advance(by: 0.3)
        XCTAssertNil(status.shown)
    }

    func testAnAskThatCannotStartLeavesAnotherRecordingVisible() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 7))
        let recording = status.shown
        status.controller.askFeedback(.preparing)
        XCTAssertEqual(status.shown, recording)
        status.controller.askFeedback(.failed(.refused(.invalidRequest)))
        XCTAssertNotNil(status.controller.askFailure)
        status.clock.advance(by: 6)
        XCTAssertEqual(status.shown, recording)
        XCTAssertEqual(status.controller.live?.isRecording, true)
    }

    func testAnOfflineAskKeepsItsNoticeThroughReconnectsUntilItExpires() {
        let status = StatusHarness()
        status.controller.askFeedback(.failed(.unavailable))
        status.clock.advance(by: 2)
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        XCTAssertEqual(status.shown?.label, "background service off")
        status.clock.advance(by: 3.1)
        XCTAssertNil(status.shown)
    }

    func testAnExcludedAppExplainsWhereToTurnAriaBackOn() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.receive(Events.dictation(.failed) { $0.errorCode = .applicationExcluded })
        status.controller.askFeedback(.failed(.refused(.applicationExcluded)))
        XCTAssertEqual(status.shown?.label, "off in this app")
        XCTAssertEqual(status.controller.askFailure?.message.contains("Settings > Apps"), true)
    }

    func testAnAskFailureKeepsItsRecoveryInTheMenuUntilTheNextAsk() throws {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.controller.askFeedback(.failed(.refused(.invalidRequest)))
        XCTAssertEqual(status.shown?.label, "chat folder unavailable")
        status.clock.advance(by: 6)
        XCTAssertNil(status.shown)
        let notice = try XCTUnwrap(status.controller.askFailure)
        XCTAssertTrue(notice.opensSettingsFile)
        XCTAssertTrue(notice.message.contains("assistant.workdir"))
        XCTAssertTrue(notice.message.contains("assistant.project_roots"))
        XCTAssertEqual(status.announcements, [notice.message])
        status.controller.askFeedback(.preparing)
        XCTAssertNil(status.controller.askFailure)
    }

    func testAskReportsAnOfflineServiceEvenWithThePillOff() {
        let status = StatusHarness()
        status.isEnabled = false
        status.controller.askFeedback(.failed(.unavailable))
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.controller.askFailure?.message, DaemonFailure.offlineMessage)
        XCTAssertEqual(status.controller.askFailure?.opensSettingsFile, false)
        status.controller.dismissAskFailure()
        XCTAssertNil(status.controller.askFailure)
    }

    func testAChatReplyReplacesARecordingThatDoesNotComeBack() {
        let status = StatusHarness()
        status.receive(Events.chat(.working, ticket: 1))
        let second = status.clock.now
        status.receive(Events.chat(.working, ticket: 2))
        status.receive(Events.dictation(.recording, recording: 1))
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))

        status.receive(Events.chat(.replied, ticket: 1))
        XCTAssertEqual(status.controller.live, .replied(copied: false))

        status.clock.advance(by: 1.3)
        XCTAssertEqual(status.controller.live, .asking("thinking", since: second))
    }

    func testARecordingWarningSurvivesReconnectionWithoutARecordingStart() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        status.receive(Events.dictation(.delivered, recording: 0) { $0.recordingIssue = .gap })
        XCTAssertEqual(status.shown?.label, "words may be missing")
        XCTAssertEqual(status.announcements, ["words may be missing"])
        status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "audio gap · return skipped")
        XCTAssertEqual(status.announcements, ["words may be missing", "return skipped"])
        XCTAssertEqual(status.priorities, [.high, .low])

        status.receive(Events.dictation(.recording, recording: 2))
        status.receive(Events.delivered(recording: 2, outcome: .inserted, words: 3))
        XCTAssertEqual(status.shown?.label, "3 words")
        XCTAssertEqual(status.announcements, ["words may be missing", "return skipped"])
    }

    func testACaptureFailureWithPartialAudioSaysTheRecordingStoppedEarly() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))
        status.receive(
            Events.dictation(.failed, recording: 0) {
                $0.recordingIssue = .truncated
                $0.errorCode = .captureFailed
            })
        XCTAssertEqual(status.shown?.label, "recording stopped early")
        status.promptNames[.recording(3)] = "Polish"
        status.promptRunsChanged.send()
        XCTAssertEqual(status.announcements, ["recording stopped early"])
        status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "Polish · stopped early · return skipped")
        XCTAssertEqual(status.announcements, ["recording stopped early", "return skipped"])
    }

    func testADeliveryFailureKeepsTheGapWhenReturnIsSkipped() {
        let cases: [(Aria_Daemon_V1_ErrorCode, String)] = [
            (.deliveryFailed, "couldn’t type"), (.deliveryTimeout, "couldn’t type"),
            (.deliveryTargetChanged, "focus moved"), (.deliveryInterrupted, "focus moved"),
            (.noTextField, "no text field"),
        ]
        for (code, reason) in cases {
            let status = StatusHarness()
            status.receive(Events.dictation(.recording))
            status.receive(Events.dictation(.delivering))
            status.receive(
                Events.dictation(.failed, recording: 0) {
                    $0.recordingIssue = .gap
                    $0.errorCode = code
                })
            let warning = "\(reason) · audio gap"
            XCTAssertEqual(status.shown?.label, warning)
            XCTAssertEqual(status.announcements, [warning])
            status.receive(Events.dictation(.returnDropped))
            XCTAssertEqual(status.shown?.label, "\(warning) · return skipped")
            XCTAssertEqual(status.announcements, [warning, "return skipped"])
            XCTAssertEqual(status.priorities, [.high, .low])
        }
    }

    func testAHiddenRecordingWarningIsNotAnnounced() {
        let status = StatusHarness()
        status.isEnabled = false
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.delivered) { $0.recordingIssue = .gap })
        status.receive(Events.dictation(.returnDropped))
        XCTAssertTrue(status.announcements.isEmpty)
        let menu = MenuBarState(
            daemon: .running, pill: status.controller.live, isSystemTranscriptionRunning: false,
            isUpdateAvailable: false)
        XCTAssertEqual(menu.accessibilityLabel, "Aria, needs attention")
    }

    func testAnUnknownRecordingIssueLeavesTheDeliveryFailureAlone() {
        let status = StatusHarness()
        status.receive(
            Events.dictation(.failed) {
                $0.recordingIssue = .UNRECOGNIZED(42)
                $0.errorCode = .deliveryFailed
            })
        XCTAssertEqual(status.shown?.label, "couldn’t type")
        XCTAssertTrue(status.announcements.isEmpty)
    }

    func testADroppedReturnBuildsOnlyOnTheForeground() {
        let status = StatusHarness()
        status.receive(Events.chat(.working, ticket: 1))
        XCTAssertEqual(status.shown?.label, "thinking")

        status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "return skipped")
    }

    func testADroppedReturnKeepsThePressItFollows() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.delivered(outcome: .copied, words: 3))
        status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "copied · 3 words · return skipped")
    }

    func testALostStreamClearsEverythingAndForgetsTheAskRecording() {
        let status = StatusHarness()
        status.controller.askFeedback(.recording(5))
        status.receive(Events.dictation(.recording, recording: 5))
        XCTAssertEqual(status.shown?.glows, true)
        status.receive(Events.chat(.replied, ticket: 9))
        XCTAssertEqual(status.controller.live, .replied(copied: false))

        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)

        // The next daemon numbers its recordings from 1 again, so 5 is a new press.
        status.receive(Events.dictation(.recording, recording: 5))
        XCTAssertEqual(status.shown?.glows, false)
    }

    private func transcriptOnlyRecording(_ id: UInt64) -> StatusHarness {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: id) { $0.route = .transcriptOnly })
        return status
    }

    func testATranscriptOnlyDeliveryClearsItsOwnRecording() {
        let status = transcriptOnlyRecording(8)
        status.receive(Events.delivered(recording: 8, outcome: .inserted, words: 2))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }

    func testDeliveryAndHistoryKeepTheirWordCounts() {
        for route: Aria_Daemon_V1_TranscriptRoute in [.deliver, .historyOnly] {
            let status = StatusHarness()
            status.receive(Events.dictation(.recording) { $0.route = route })
            status.receive(Events.delivered(outcome: .unspecified, words: 12))
            XCTAssertEqual(status.controller.live, .delivered(.unknown, words: 12))
        }
    }

    func testATranscriptOnlyRecordingStillShowsFailures() {
        let status = transcriptOnlyRecording(1)
        status.receive(Events.dictation(.failed) { $0.errorCode = .noSpeech })
        XCTAssertEqual(status.controller.live, .noSpeech)

        status.receive(Events.dictation(.recording, recording: 2) { $0.route = .transcriptOnly })
        status.receive(Events.dictation(.failed, recording: 2) { $0.errorCode = .transcriptionFailed })
        XCTAssertEqual(status.controller.live, .failed("couldn’t transcribe"))
    }

    func testATranscriptOnlyGapWarnsUntilItsExpiry() {
        let status = transcriptOnlyRecording(7)
        status.receive(Events.dictation(.delivered, recording: 0) { $0.recordingIssue = .gap })
        XCTAssertEqual(status.controller.live, .recordingWarning(.gap, .delivered(.unknown)))
        XCTAssertEqual(status.announcements, ["words may be missing"])
        status.clock.advance(by: 4)
        XCTAssertNil(status.controller.live)
    }

    func testOnlyTheCommandReportsItsIncompleteRecordingInEitherOrder() {
        for isAsk in [true, false] {
            for resultFirst in [true, false] {
                let status = StatusHarness()
                if isAsk {
                    status.controller.askFeedback(.preparing)
                    status.controller.askFeedback(.recording(7))
                } else {
                    status.promptNames[.recording(7)] = "Polish"
                }
                status.receive(Events.dictation(.recording, recording: 7) { $0.route = .transcriptOnly })
                status.receive(Events.dictation(.transcribing))
                let delivered = Events.dictation(.delivered, recording: 0) { $0.recordingIssue = .gap }
                if !resultFirst { status.receive(delivered) }
                if isAsk {
                    status.controller.askFeedback(.incompleteRecording)
                } else {
                    status.refusals.send(
                        .init(prompt: "Polish", recording: .recording(7), failure: .incompleteRecording))
                }
                if resultFirst { status.receive(delivered) }

                let prefix = isAsk ? "" : "Polish · "
                XCTAssertEqual(status.shown?.label, "\(prefix)not sent · incomplete recording")
                XCTAssertEqual(status.priorities, [.high])
            }
        }
    }

    func testALateIncompleteRecordingCannotReplaceAnotherPress() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.controller.askFeedback(.recording(5))
        status.receive(Events.dictation(.recording, recording: 6) { $0.route = .deliver })
        status.receive(Events.dictation(.transcribing))
        status.controller.askFeedback(.incompleteRecording)
        status.refusals.send(.init(prompt: "Polish", recording: .recording(4), failure: .incompleteRecording))
        XCTAssertEqual(status.controller.live, .transcribing)
        XCTAssertNotNil(status.controller.askFailure)
    }

    func testALateAskIdentityClarifiesTheWarningWithoutRepeatingIt() {
        let status = StatusHarness()
        status.controller.askFeedback(.preparing)
        status.receive(Events.dictation(.recording, recording: 7) { $0.route = .transcriptOnly })
        status.receive(Events.dictation(.delivered, recording: 0) { $0.recordingIssue = .gap })
        status.controller.askFeedback(.recording(7))
        status.controller.askFeedback(.incompleteRecording)

        XCTAssertEqual(status.shown?.label, "not sent · incomplete recording")
        XCTAssertEqual(status.announcements.count, 1)
    }

    func testATranscriptOnlyCompletionKeepsTheRefusalsOwnExpiry() {
        for issue: Aria_Daemon_V1_RecordingIssue in [.unspecified, .gap] {
            let status = transcriptOnlyRecording(7)
            status.receive(Events.dictation(.transcribing, recording: 7))
            status.refuse(prompt: "Polish")
            let refusal = status.controller.live
            XCTAssertEqual(refusal, .failed("Polish · file unavailable"))

            status.clock.advance(by: 4)
            status.receive(Events.dictation(.delivered, recording: 0) { $0.recordingIssue = issue })
            XCTAssertEqual(status.controller.live, refusal)
            XCTAssertTrue(status.announcements.isEmpty)

            status.clock.advance(by: 0.9)
            XCTAssertEqual(status.controller.live, refusal)
            status.clock.advance(by: 0.2)
            XCTAssertNil(status.controller.live)
        }
    }

    func testARecordingsVocabularyShowsUntilTheNextRecording() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))

        status.receive(Events.dictation(.vocabulary, recording: 2) { $0.readiness = .ready })
        XCTAssertNil(status.shown?.vocabulary)

        status.receive(Events.dictation(.vocabulary, recording: 3) { $0.readiness = .loading })
        XCTAssertEqual(status.shown?.vocabulary, .loading)
        status.receive(Events.dictation(.vocabulary, recording: 3) { $0.readiness = .ready })
        XCTAssertEqual(status.shown?.vocabulary, .ready)
        status.receive(Events.dictation(.vocabulary, recording: 3) { $0.readiness = .empty })
        XCTAssertNil(status.shown?.vocabulary)

        status.receive(Events.dictation(.recording, recording: 4))
        XCTAssertNil(status.shown?.vocabulary)
    }

    func testATooQuietRecordingSaysSoOnceUntilItIsAudibleOrOver() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))
        XCTAssertEqual(status.shown?.isTooQuiet, false)

        status.receive(Events.dictation(.loudness, recording: 2) { $0.loudness = .tooQuiet })
        XCTAssertEqual(status.shown?.isTooQuiet, false)

        status.receive(Events.dictation(.loudness, recording: 3) { $0.loudness = .tooQuiet })
        XCTAssertEqual(status.shown?.isTooQuiet, true)
        status.receive(Events.dictation(.capturing, recording: 3))
        XCTAssertEqual(status.announcements, [Pill.tooQuiet])
        status.receive(Events.dictation(.loudness, recording: 3) { $0.loudness = .audible })
        XCTAssertEqual(status.shown?.isTooQuiet, false)

        status.receive(Events.dictation(.loudness, recording: 3) { $0.loudness = .tooQuiet })
        status.receive(Events.dictation(.transcribing, recording: 3))
        XCTAssertEqual(status.shown?.isTooQuiet, false)
        status.receive(Events.dictation(.recording, recording: 4))
        XCTAssertEqual(status.shown?.isTooQuiet, false)
    }

    func testTheShownPillRedrawsWhileItsStateStays() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))
        let recording = status.controller.live

        status.receive(Events.dictation(.capturing, recording: 3) { $0.phone = .init() })
        XCTAssertEqual(status.shown?.capturedOn, .attachedPhone)

        status.receive(
            Events.dictation(.speakerChanged, recording: 3) { $0.heard = .keptOut })
        XCTAssertEqual(status.shown?.voice, .keptOut)

        status.promptNames[.recording(3)] = "Polish"
        status.promptRunsChanged.send()
        XCTAssertEqual(status.shown?.label, "Polish")
        XCTAssertEqual(status.shown?.glows, false)
        XCTAssertEqual(status.controller.live, recording)
    }

    func testARedrawLeavesTheExpiryRunning() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))
        status.receive(Events.delivered(recording: 3, outcome: .inserted, words: 1))
        status.clock.advance(by: 1)
        status.promptNames[.recording(3)] = "Polish"
        status.promptRunsChanged.send()
        XCTAssertEqual(status.shown?.label, "Polish · 1 word")

        status.clock.advance(by: 0.3)
        XCTAssertNil(status.controller.live)
    }

    func testASwitchedOffPillHidesWhileTheMenuBarFollows() async {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        XCTAssertNotNil(status.shown)

        status.isEnabled = false
        NotificationCenter.default.post(name: UserDefaults.didChangeNotification, object: nil)
        // The controller hears the notice on the main operation queue. An
        // operation queued after it runs once the controller has.
        await withCheckedContinuation { continuation in
            OperationQueue.main.addOperation { continuation.resume() }
        }
        XCTAssertNil(status.shown)
        let draws = status.draws.count

        status.receive(Events.dictation(.transcribing))
        XCTAssertEqual(status.controller.live, .transcribing)
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.draws.count, draws)
    }

    func testAReplacedNoticeNeverEndsTheOneThatReplacedIt() {
        let status = StatusHarness()
        status.controller.noteDelivery(.success(.copied))
        status.refuse(prompt: "Polish")
        let refusal = status.controller.live
        XCTAssertEqual(refusal, .failed("Polish · file unavailable"))

        // The copied reply would have ended at 4 seconds, the refusal at 5.
        status.clock.advance(by: 4.1)
        XCTAssertEqual(status.controller.live, refusal)
        status.clock.advance(by: 1)
        XCTAssertNil(status.controller.live)
    }

    func testQueuedWordsWaitForTheStartAppUntilOneTypes() {
        let status = StatusHarness()
        // An app with no bundle ID has no icon, so the pill says "waiting".
        status.frontmostApp = nil
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.segmentQueued))
        XCTAssertEqual(status.shown?.label, "waiting")

        status.receive(Events.dictation(.segmentDelivered))
        XCTAssertNil(status.shown?.label)
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))
    }

    func testAChatClaimedAfterItShowedLeavesThePillWithItsReply() {
        let status = StatusHarness()
        status.receive(Events.chat(.working, ticket: 4))
        XCTAssertEqual(status.shown?.label, "thinking")

        // The palette learns it owns the ticket only after the pill showed it.
        status.controller.skips = { $0 == 4 }
        status.receive(Events.chat(.replied, ticket: 4))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }

    func testAChatSomethingElseShowsNeverReachesThePill() {
        let status = StatusHarness()
        status.controller.skips = { $0 == 4 }
        status.receive(Events.chat(.working, ticket: 4))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }
}
