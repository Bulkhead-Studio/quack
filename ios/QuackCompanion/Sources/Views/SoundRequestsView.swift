// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import SwiftUI
import QuackKit
import AVFoundation
import UniformTypeIdentifiers

extension Locale {
    /// A primarily English app can receive an English environment locale
    /// even when the owner's preferred language is Hebrew.
    var prefersHebrewSounds: Bool {
        language.languageCode?.identifier == "he"
            || Locale.preferredLanguages.first.map { Locale.Language(identifier: $0).languageCode?.identifier } == "he"
    }
}

private extension SoundDraft.DeliveryIssue {
    func guidance(hebrew: Bool) -> String {
        switch self {
        case .duplicate:
            hebrew ? "אחת ההקלטות כבר קיימת. צריך לבחור הקלטה אחרת." : "A recording is already in this pack. Choose a different one."
        case .recording:
            hebrew ? "הצג לא קיבל את ההקלטה. צריך לבחור הקלטה אחרת." : "The display couldn’t use a recording. Choose another clip."
        case .picture:
            hebrew ? "צריך לבחור תמונה אחרת לכל הקלטה." : "Choose a different picture for each recording."
        case .titles:
            hebrew ? "כדאי לבדוק את השמות בעברית ובאנגלית. עד ארבע מילים לכל שם." : "Check both names. Use up to four words in each language."
        case .storage:
            hebrew ? "הצג לא הצליח לשמור את החבילה. כדאי לבדוק את שטח האחסון." : "The display couldn’t save the pack. Check its storage."
        case .full:
            hebrew ? "אין בחבילה מקום להקלטות נוספות." : "This pack has no room for more recordings."
        case .access:
            hebrew ? "כדי להמשיך צריך להתחבר מחדש עם הרשאת בעלים." : "Reconnect to this display as an owner."
        case .changed:
            hebrew ? "הבקשה השתנתה בצג. כדאי לרענן את רשימת הבקשות." : "The request changed on the display. Refresh the request list."
        }
    }
}

struct SoundRequestsView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.locale) private var locale
    @Bindable var coordinator: FlockCoordinator
    let homeID: String
    @State private var editing: SoundDraft?
    @State private var loading = false
    @State private var failed = false

    private var center: SoundRequestCenter { coordinator.soundRequests }
    private var rooms: [SoundRoom] { coordinator.soundRooms(in: homeID) }
    private var drafts: [SoundDraft] { center.visible(home: homeID, rooms: rooms) }
    private var he: Bool { locale.prefersHebrewSounds }
    private func t(_ en: String, _ iw: String) -> String { he ? iw : en }
    private var requests: [SoundRequestGroup] {
        if coordinator.isDemoMode, let demo = rooms.first {
            return SoundRequestGroup.merge([demo.id: [
                SoundRequest(id: "demo-dragon", name: "dragon"),
                SoundRequest(id: "demo-helicopter", name: "helicopter", more: true,
                             packID: "helicopter", hebrew: "מסוק", category: "vehicles")
            ]])
        }
        return center.pending(rooms: rooms)
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                QuackSectionEyebrow(title: t("Requests", "בקשות"))
                if loading { ProgressView().frame(maxWidth: .infinity) }
                if failed || rooms.isEmpty {
                    notice(t("Connect as an owner to review requests.", "כדי לבדוק בקשות צריך להתחבר עם הרשאת בעלים."))
                }
                let offline = rooms.filter { center.offline.contains($0.id) }.map(\.name)
                if !offline.isEmpty {
                    notice(t("Couldn’t check ", "לא ניתן לבדוק את ") + offline.joined(separator: ", "))
                }
                if !loading && !failed && offline.isEmpty && !rooms.isEmpty && requests.isEmpty && drafts.isEmpty {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 10) {
                            Image(systemName: "waveform").foregroundStyle(palette.warmAccent.color).font(.title)
                            Text(t("No requests yet", "אין עדיין בקשות")).font(QuackFont.headline())
                            Text(t("When a sound is missing, Quack asks before saving its name here.",
                                   "כשצליל חסר, הבקשה נשמרת כאן רק אחרי אישור בצג."))
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                }
                ForEach(requests) { group in
                    let draft = SoundDraft(homeID: homeID, group: group)
                    row(draft, status: draft.request.more ? t("Another recording", "הקלטה נוספת")
                                                          : t("New sound", "צליל חדש"))
                }
                if !drafts.isEmpty {
                    QuackSectionEyebrow(title: t("Review and delivery", "בדיקה ושליחה"))
                    ForEach(drafts) { draft in
                        if draft.phase == .approved {
                            delivery(draft)
                        } else {
                            row(draft, status: draft.phase == .review ? t("Private draft", "טיוטה פרטית")
                                                                    : t("Needs attention", "נדרשת פעולה"))
                        }
                    }
                }
                if coordinator.isDemoMode {
                    notice(t("Demo requests stay on this screen.", "בקשות לדוגמה מוצגות רק במסך הזה."))
                }
            }
            .padding(18)
            .quackReadingColumn()
        }
        .environment(\.layoutDirection, he ? .rightToLeft : .leftToRight)
        .background(palette.screenBg.color.ignoresSafeArea())
        .navigationTitle(t("Sounds", "צלילים"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            Button { Task { await refresh() } } label: {
                Image(systemName: "arrow.clockwise")
            }
            .accessibilityLabel(t("Refresh requests", "רענון בקשות"))
            .disabled(loading)
        }
        .task(id: rooms.map(\.id)) { await refresh() }
        .refreshable { await refresh() }
        .sheet(item: $editing, onDismiss: { Task { await refresh() } }) { draft in
            SoundRequestEditor(coordinator: coordinator, draft: draft)
                .environment(\.quackPalette, palette)
                .environment(\.layoutDirection, he ? .rightToLeft : .leftToRight)
        }
    }

    private func notice(_ text: String) -> some View {
        Text(text).font(QuackFont.caption()).foregroundStyle(palette.idleInk.color)
    }

    private func row(_ draft: SoundDraft, status: String) -> some View {
        let originNames = rooms.filter { draft.origins[$0.id] != nil }.map(\.name).joined(separator: ", ")
        return Button { editing = draft } label: {
            QuackBentoCard(role: .panel) {
                HStack(spacing: 14) {
                    Image(systemName: draft.request.more ? "waveform.badge.plus" : "speaker.wave.2")
                        .font(.title2).foregroundStyle(palette.warmAccent.color).frame(width: 32)
                    VStack(alignment: .leading, spacing: 5) {
                        Text(draft.displayName(hebrew: he))
                            .font(QuackFont.headline())
                        notice([originNames, status].filter { !$0.isEmpty }.joined(separator: " · "))
                    }
                    Spacer()
                    if center.busy.contains(draft.id) { ProgressView() }
                    else { Image(systemName: "chevron.forward").foregroundStyle(palette.idleInk.color) }
                }
            }
        }
        .buttonStyle(.plain)
        .disabled(center.busy.contains(draft.id))
        .accessibilityIdentifier(coordinator.isDemoMode ? "sound.request.\(draft.request.key)" : "sound.request")
    }

    private func delivery(_ draft: SoundDraft) -> some View {
        QuackBentoCard(role: .panel) {
            VStack(alignment: .leading, spacing: 12) {
                Text(he ? draft.hebrew : draft.english).font(QuackFont.headline())
                ForEach(draft.destinations.keys.sorted(), id: \.self) { id in
                    let room = rooms.first { $0.id == id }
                    HStack {
                        Text(room?.name ?? t("Unavailable display", "צג לא זמין"))
                        Spacer()
                        switch draft.destinations[id] {
                        case .installed: Label(t("Installed", "הותקן"), systemImage: "checkmark.circle.fill")
                                .foregroundStyle(QuackTokens.Semantic.ok.color)
                        case .pending: Label(t("Pending", "בהמתנה"), systemImage: "clock")
                        default: Label(t("Check display", "בדיקת הצג"), systemImage: "exclamationmark.triangle")
                        }
                    }
                    .font(QuackFont.caption())
                    if let issue = draft.deliveryIssues[id] { notice(issue.guidance(hebrew: he)) }
                }
                if draft.destinations.values.contains(.pending) {
                    notice(t("Approved sounds install quietly when Companion reconnects.",
                             "צלילים שאושרו יותקנו בשקט כשהאפליקציה תתחבר שוב."))
                    QuackActionButton(title: t("Check again", "בדיקה חוזרת"), systemImage: "arrow.clockwise",
                                      tone: .panel, isLoading: center.busy.contains(draft.id)) {
                        Task { do { try await center.deliver(draft.id, rooms: rooms) } catch { failed = true } }
                    }
                } else {
                    if draft.destinations.values.contains(.needsAttention) {
                        notice(t("Review the saved pairs for the affected displays. Installed copies will stay as they are.",
                                 "אפשר לבדוק שוב את הצמדים שנשמרו עבור הצגים שדחו אותם. ההתקנות שהושלמו לא ישתנו."))
                        if draft.rejectedRooms.isSubset(of: Set(rooms.map(\.id))) {
                            QuackActionButton(title: t("Review again", "בדיקה חוזרת"), systemImage: "pencil",
                                              tone: .panel, isLoading: center.busy.contains(draft.id)) {
                                Task {
                                    do { editing = try await center.reviewRejected(draft.id) }
                                    catch { failed = true }
                                }
                            }
                        } else {
                            notice(t("Reconnect as an owner to correct the package.",
                                     "כדי לתקן את החבילה צריך להתחבר שוב עם הרשאת בעלים."))
                        }
                    } else {
                        QuackActionButton(title: t("Done", "סיום"), tone: .panel) {
                            Task { do { try await center.dismissReceipt(draft.id) } catch { failed = true } }
                        }
                    }
                }
            }
        }
    }

    private func refresh() async {
        guard !loading, !coordinator.isDemoMode, !rooms.isEmpty else { return }
        loading = true
        defer { loading = false }
        do {
            try await center.refresh(rooms)
            failed = false
        } catch { failed = true }
    }
}

@MainActor @Observable
private final class SoundAudition: NSObject, AVAudioPlayerDelegate {
    private var player: AVAudioPlayer?
    private(set) var current: UUID?
    private var finished: (() -> Void)?

    func stop() {
        player?.stop()
        player = nil
        current = nil
        finished = nil
    }

    func play(_ choice: SoundChoice, heard: @escaping () -> Void) throws {
        stop()
        let session = AVAudioSession.sharedInstance()
        // Never preview over AirPlay, an HDMI display, or a room speaker.
        let allowed: Set<AVAudioSession.Port> = [.builtInReceiver, .builtInSpeaker, .headphones]
        guard !session.currentRoute.outputs.isEmpty,
              session.currentRoute.outputs.allSatisfy({ allowed.contains($0.portType) }) else {
            throw SoundMedia.Failure.invalidAudio
        }
        let output = try AVAudioPlayer(data: choice.pair.audio)
        output.delegate = self
        guard output.play() else { throw SoundMedia.Failure.invalidAudio }
        player = output
        finished = heard
        current = choice.id
    }

    nonisolated func audioPlayerDidFinishPlaying(_ player: AVAudioPlayer, successfully flag: Bool) {
        let id = ObjectIdentifier(player)
        Task { @MainActor [weak self] in
            guard let self, let active = self.player, ObjectIdentifier(active) == id else { return }
            if flag { self.finished?() }
            self.stop()
        }
    }
}

struct SoundRequestEditor: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.dismiss) private var dismiss
    @Environment(\.locale) private var locale
    @Environment(\.scenePhase) private var scenePhase
    @Bindable var coordinator: FlockCoordinator
    @State var draft: SoundDraft
    @State private var audition = SoundAudition()
    @State private var key = ""
    @State private var message: String?
    @State private var working = false
    @State private var confirmCharge = false
    @State private var confirmDecline = false
    @State private var importing = false
    @State private var photo = false
    @State private var replacing: UUID?

    private var he: Bool { locale.prefersHebrewSounds }
    private func t(_ en: String, _ iw: String) -> String { he ? iw : en }
    private var center: SoundRequestCenter { coordinator.soundRequests }
    private var rooms: [SoundRoom] {
        let targets = draft.rejectedRooms
        return coordinator.soundRooms(in: draft.homeID).filter { targets.isEmpty || targets.contains($0.id) }
    }
    private var title: String { draft.displayName(hebrew: he) }
    private var claimedElsewhere: Bool {
        draft.origins.values.contains(where: { $0.draftID != nil && $0.draftID != draft.id })
    }
    private var hasAccess: Bool {
        let required = draft.rejectedRooms.isEmpty ? Set(draft.origins.keys) : draft.rejectedRooms
        return required.isSubset(of: Set(rooms.map(\.id)))
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let message {
                        Text(message).font(QuackFont.body()).foregroundStyle(palette.warmAccent.color)
                    }
                    if !hasAccess {
                        note(t("This request needs owner access to its original displays.",
                               "לבקשה זו נדרשת הרשאת בעלים בצגים המקוריים."))
                    } else if claimedElsewhere {
                        note(t("Another phone has this draft. Continue there or decline the request here.",
                               "הטיוטה נמצאת בטלפון אחר. אפשר להמשיך שם או לדחות את הבקשה כאן."))
                    } else if draft.phase == .declining {
                        note(t("Reconnect to the original displays and finish declining. No draft will be sent.",
                               "כדי להשלים את הדחייה צריך להתחבר שוב לצגים המקוריים. הטיוטה לא תישלח."))
                    } else if draft.phase == .reserving {
                        sourceCard
                    } else if draft.phase == .review {
                        review
                    }
                    if hasAccess {
                        QuackActionButton(title: draft.phase == .declining ? t("Finish declining", "השלמת הדחייה")
                                                                          : t("Decline request", "דחיית הבקשה"),
                                          systemImage: "xmark",
                                          tone: .danger, fullWidth: true, isDisabled: coordinator.isDemoMode) {
                            confirmDecline = true
                        }
                    }
                }
                .padding(18)
                .quackReadingColumn()
                .disabled(working)
            }
            .background(palette.screenBg.color.ignoresSafeArea())
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(draft.phase == .review ? t("Save draft", "שמירת טיוטה") : t("Close", "סגירה")) {
                        audition.stop()
                        if draft.phase == .review {
                            run { try await center.saveEdits(draft); dismiss() }
                        } else { dismiss() }
                    }
                    .disabled(working)
                }
            }
            .safeAreaInset(edge: .bottom) {
                if working {
                    HStack {
                        ProgressView()
                        Text(t("Saving privately…", "שמירה פרטית…"))
                            .font(QuackFont.caption())
                    }
                    .frame(maxWidth: .infinity).padding().background(.regularMaterial)
                }
            }
        }
        .interactiveDismissDisabled(working || draft.phase == .review)
        .onDisappear { audition.stop(); key = "" }
        .onChange(of: scenePhase) { _, phase in if phase != .active { audition.stop() } }
        .onReceive(NotificationCenter.default.publisher(for: AVAudioSession.routeChangeNotification)) { _ in audition.stop() }
        .confirmationDialog(t("Generate three effects?", "ליצור שלושה אפקטים?"), isPresented: $confirmCharge, titleVisibility: .visible) {
            Button(t("Generate · about \(SoundSources.estimatedCredits) credits", "יצירה · כ־\(SoundSources.estimatedCredits) קרדיטים")) {
                let secret = key.trimmingCharacters(in: .whitespacesAndNewlines)
                key = ""
                start(.effects(secret))
            }
        } message: {
            Text(t("ElevenLabs charges your account. Three four-second sound effects. You’ll review each before sharing.",
                   "החיוב יתבצע בחשבון ElevenLabs עבור שלושה אפקטים בני ארבע שניות. אפשר לבדוק כל אחד לפני השיתוף."))
        }
        .confirmationDialog(t("Decline this request?", "לדחות את הבקשה?"), isPresented: $confirmDecline, titleVisibility: .visible) {
            Button(t("Decline and delete draft", "דחייה ומחיקת הטיוטה"), role: .destructive) {
                run { try await center.decline(draft, rooms: rooms); dismiss() }
            }
        }
        .fileImporter(isPresented: $importing, allowedContentTypes: photo ? [.image] : [.audio]) { result in
            if case .success(let url) = result { importFile(url) }
        }
    }

    private func note(_ text: String) -> some View {
        Text(text).font(QuackFont.caption()).foregroundStyle(palette.idleInk.color).fixedSize(horizontal: false, vertical: true)
    }

    private var sourceCard: some View {
        QuackBentoCard(role: .panel) {
            VStack(alignment: .leading, spacing: 14) {
                QuackSectionEyebrow(title: t("Approve a private draft", "אישור הכנת טיוטה פרטית"))
                Text(draft.canGenerate ? t("Three fictional effects", "שלושה אפקטים דמיוניים")
                                       : t("Find real recordings", "חיפוש הקלטות אמיתיות"))
                    .font(QuackFont.headline())
                if draft.request.more {
                    note(t("The existing recording stays available.", "ההקלטה הקיימת נשארת זמינה."))
                }
                if draft.canGenerate {
                    Text(t("About \(SoundSources.estimatedCredits) credits for three 4-second effects",
                           "כ־\(SoundSources.estimatedCredits) קרדיטים לשלושה אפקטים בני ארבע שניות"))
                        .font(QuackFont.body()).fontWeight(.semibold)
                    note(t("Your key and effect descriptions go to ElevenLabs. Openverse receives the sound name for pictures.",
                           "המפתח ותיאורי האפקטים נשלחים ל־\u{2066}ElevenLabs\u{2069}. לחיפוש תמונות נשלח שם הצליל ל־\u{2066}Openverse\u{2069}."))
                    SecureField(t("ElevenLabs key for this draft", "מפתח ElevenLabs לטיוטה זו"), text: $key)
                        .textFieldStyle(.roundedBorder).autocorrectionDisabled().textInputAutocapitalization(.never)
                        .environment(\.layoutDirection, .leftToRight)
                        .disabled(coordinator.isDemoMode)
                    QuackActionButton(title: t("Review generation cost", "בדיקת עלות היצירה"), systemImage: "sparkles",
                                      fullWidth: true, isDisabled: key.trimmingCharacters(in: .whitespaces).isEmpty || coordinator.isDemoMode) {
                        confirmCharge = true
                    }
                } else {
                    note(t("Search Openverse for CC0 field recordings and public domain photos. Only the sound name is shared. Check each match before adding it.",
                           "חיפוש ב־Openverse אחר הקלטות שטח ברישיון CC0 ותמונות בנחלת הכלל. רק שם הצליל נשלח. כדאי לבדוק כל התאמה לפני ההוספה."))
                    QuackActionButton(title: t("Approve and search", "אישור וחיפוש"), systemImage: "magnifyingglass",
                                      fullWidth: true, isDisabled: coordinator.isDemoMode) { start(.recordings) }
                }
                QuackActionButton(title: t("Use my own files", "בחירה מהקבצים שלי"), systemImage: "folder",
                                  tone: .panel, fullWidth: true, isDisabled: coordinator.isDemoMode) { start(.files) }
            }
        }
    }

    private var review: some View {
        Group {
            QuackBentoCard(role: .panel) {
                VStack(alignment: .leading, spacing: 12) {
                    QuackSectionEyebrow(title: t("Private draft", "טיוטה פרטית"))
                    ForEach(rooms) { room in
                        if let issue = draft.deliveryIssues[room.id] {
                            note(room.name + " · " + issue.guidance(hebrew: he))
                        }
                    }
                    labels(english: $draft.english, hebrew: $draft.hebrew)
                    if draft.request.category == nil {
                        Picker(t("Category", "קטגוריה"), selection: $draft.category) {
                            Text(t("Animals", "בעלי חיים")).tag("animals")
                            Text(t("Vehicles", "כלי רכב")).tag("vehicles")
                            Text(t("Nature", "טבע")).tag("nature")
                            Text(t("Everyday", "יום יום")).tag("everyday")
                            Text(t("Instruments", "כלי נגינה")).tag("instruments")
                            Text(t("Fantasy", "דמיון")).tag("fantasy")
                        }
                        .disabled(draft.choices.contains { $0.pair.source == "elevenlabs" })
                    }
                    note(t("Listen on this phone. Check each picture and both names, then choose at least two different pairs.",
                           "כאן אפשר להאזין בטלפון, לבדוק את התמונה ואת שני השמות ולבחור לפחות שני צמדים שונים."))
                }
            }
            ForEach($draft.choices) { $choice in
                choiceCard($choice)
            }
            if draft.choices.count < 3 {
                QuackActionButton(title: t("Add recording from Files", "הוספת הקלטה מקבצים"), systemImage: "plus",
                                  tone: .panel, fullWidth: true) { selectFile(for: nil, image: false) }
            }
            QuackBentoCard(role: .panel) {
                VStack(alignment: .leading, spacing: 10) {
                    Text(t("\(draft.selectedPairs.count) selected", "נבחרו \(draft.selectedPairs.count)"))
                        .font(QuackFont.headline())
                    note(t("Install quietly on ", "התקנה שקטה בצגים ") + rooms.map(\.name).joined(separator: ", "))
                    if draft.choices.count < 2 {
                        note(t("Fewer than two recordings. Add a file to finish this draft.", "יש פחות משתי הקלטות. כדי להשלים את הטיוטה צריך להוסיף קובץ."))
                    } else if !draft.canApprove {
                        note(t("Choose distinct clips and pictures. Use a short English and Hebrew name for each.",
                               "צריך לבחור הקלטות ותמונות שונות ולתת לכל זוג שם קצר באנגלית ובעברית."))
                    }
                    QuackActionButton(title: t("Approve and install", "אישור והתקנה"), systemImage: "checkmark",
                                      fullWidth: true, isDisabled: !draft.canApprove || !hasAccess || coordinator.isDemoMode) {
                        run { try await center.approve(draft, rooms: rooms); dismiss() }
                    }
                }
            }
        }
    }

    private func labels(english: Binding<String>, hebrew: Binding<String>) -> some View {
        VStack(spacing: 8) {
            TextField("English", text: english).environment(\.layoutDirection, .leftToRight)
            TextField("עברית", text: hebrew).environment(\.layoutDirection, .rightToLeft)
        }
        .textFieldStyle(.roundedBorder)
    }

    private func choiceCard(_ binding: Binding<SoundChoice>) -> some View {
        let choice = binding.wrappedValue
        return QuackBentoCard(role: .panel) {
            ViewThatFits(in: .horizontal) {
                HStack(alignment: .center, spacing: 20) {
                    picture(choice).frame(width: 262)
                    controls(binding).frame(minWidth: 285)
                }
                VStack(alignment: .leading, spacing: 12) {
                    picture(choice).frame(maxWidth: .infinity)
                    controls(binding)
                }
            }
        }
    }

    private func picture(_ choice: SoundChoice) -> some View {
        Button { selectFile(for: choice.id, image: true) } label: {
            if let image = UIImage(data: choice.pair.image) {
                Image(uiImage: image).resizable().aspectRatio(contentMode: .fit)
                    .clipShape(RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                    .overlay(alignment: .bottomTrailing) {
                        Image(systemName: "photo.badge.plus").padding(10)
                            .background(.ultraThinMaterial, in: Circle()).padding(8)
                    }
                    .frame(maxHeight: 245)
            } else {
                Label(t("Choose a matching picture", "בחירת תמונה מתאימה"), systemImage: "photo.badge.plus")
                    .frame(maxWidth: .infinity, minHeight: 88)
            }
        }
        .accessibilityLabel(t("Choose picture", "בחירת תמונה"))
    }

    private func controls(_ binding: Binding<SoundChoice>) -> some View {
        let choice = binding.wrappedValue
        let playing = audition.current == choice.id
        let listen = choice.auditioned ? t("Listen again", "האזנה חוזרת") : t("Listen", "האזנה")
        return VStack(alignment: .leading, spacing: 10) {
            HStack {
                QuackActionButton(title: playing ? t("Stop", "עצירה") : listen,
                                  systemImage: playing ? "stop.fill" : "play.fill", tone: .sky, compact: true) {
                    if playing { audition.stop(); return }
                    do {
                        try audition.play(choice) {
                            if let index = draft.choices.firstIndex(where: { $0.id == choice.id }) {
                                draft.choices[index].auditioned = true
                            }
                        }
                    } catch {
                        message = t("Use this phone or wired headphones to listen.", "אפשר להאזין בטלפון הזה או באוזניות חוטיות.")
                    }
                }
                Spacer()
                Button(t("Replace audio", "החלפת הקלטה")) { selectFile(for: choice.id, image: false) }
                    .font(QuackFont.caption()).frame(minHeight: 44)
            }
            note(choice.pair.source == "elevenlabs" ? t("Generated effect", "אפקט שנוצר בבינה מלאכותית")
                 : choice.pair.source == "import" ? t("From Files", "מקבצים") : "CC0 · \(choice.pair.source)")
            labels(english: binding.pair.english, hebrew: binding.pair.hebrew)
            Toggle(t("Sometimes say this subtype’s name", "לציין מדי פעם את שם הסוג"), isOn: binding.pair.subtype)
                .font(QuackFont.caption())
            if choice.pair.subtype {
                note(t("Only if the recording and photo both match the named breed or species.",
                       "רק אם גם ההקלטה וגם התמונה מתאימות לגזע או למין שבשם."))
            }
            Toggle(t("Include this pair", "הוספת הצמד"), isOn: binding.selected)
                .disabled(!choice.auditioned || choice.pair.image.isEmpty)
        }
    }

    private func selectFile(for id: UUID?, image: Bool) {
        audition.stop()
        photo = image
        replacing = id
        importing = true
    }

    private func importFile(_ url: URL) {
        let isPhoto = photo
        let id = replacing
        run {
            let data = try await Task.detached(priority: .userInitiated) {
                try SoundMedia.imported(url, image: isPhoto)
            }.value
            if let id, let i = draft.choices.firstIndex(where: { $0.id == id }) {
                draft.choices[i].selected = false
                draft.choices[i].pair.subtype = false
                if isPhoto {
                    draft.choices[i].pair.image = data
                    draft.choices[i].pair.imageSource = "import"
                } else {
                    draft.choices[i].auditioned = false
                    draft.choices[i].pair.source = "import"
                    draft.choices[i].pair.audio = data
                }
            } else if !isPhoto && draft.choices.count < 3 {
                draft.choices.append(SoundChoice(pair: SoundPair(english: "", hebrew: "", audio: data)))
            }
            try await center.saveEdits(draft)
        }
    }

    private func start(_ source: SoundRequestCenter.Source) {
        guard !coordinator.isDemoMode else { return }
        run {
            try await center.prepare(draft, rooms: rooms, source: source)
            if let result = center.drafts[draft.id] { draft = result }
        }
    }

    private func run(_ operation: @escaping @MainActor () async throws -> Void) {
        guard !working else { return }
        working = true
        audition.stop()
        message = nil
        Task {
            defer { working = false }
            do { try await operation() }
            catch {
                if let saved = center.drafts[draft.id], saved.phase != draft.phase { draft = saved }
                switch error {
                case SoundSources.Failure.providerStopped:
                    message = t("Generation stopped. Check your account before any new request. Saved results are private.",
                                "היצירה נעצרה. כדאי לבדוק את החשבון לפני בקשה חדשה. התוצאות שנשמרו נשארות פרטיות.")
                case is SoundMedia.Failure:
                    message = t("Choose a clear recording or a landscape picture at least 1280 × 800.",
                                "צריך לבחור הקלטה ברורה או תמונה לרוחב בגודל 1280 × 800 לפחות.")
                default:
                    message = t("Couldn’t finish. Check the displays and refresh requests. No automatic generation will run.",
                                "הפעולה לא הושלמה. כדאי לבדוק את הצגים ולרענן את הבקשות. היצירה לא תתחיל שוב אוטומטית.")
                }
            }
        }
    }
}
