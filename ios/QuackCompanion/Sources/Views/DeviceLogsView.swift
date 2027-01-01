// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

/// Native iOS grouped list viewer for Owner device logs, voice TurnTraces, and wake telemetry
/// (`GET /api/logs`), with Severity, Type, Timeframe, and Search filters plus tap-to-inspect detail.
struct DeviceLogsView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    private let homeId: String
    @State private var selectedUnitId: String
    @State private var severityFilter: DeviceLogSeverityFilter = .all
    @State private var typeFilter: DeviceLogTypeFilter = .all
    @State private var timeframe: DeviceLogTimeframe = .hour24
    @State private var searchText = ""

    @State private var response: DeviceLogsResponse?
    @State private var isLoading = false
    @State private var loadError: String?
    @State private var loadGeneration: Int = 0

    init(coordinator: FlockCoordinator, initialUnit: SavedUnit, homeId: String) {
        self.coordinator = coordinator
        self.homeId = homeId
        _selectedUnitId = State(initialValue: initialUnit.id)
    }

    private var savedUnits: [SavedUnit] {
        coordinator.logDisplays(in: homeId)
    }

    private var selectedUnit: SavedUnit? {
        savedUnits.first(where: { $0.id == selectedUnitId }) ?? savedUnits.first
    }

    private var filterTaskKey: String {
        "\(selectedUnit?.id ?? "")|\(severityFilter.rawValue)|\(typeFilter.rawValue)|\(timeframe.rawValue)|\(searchText)"
    }

    private var hasActiveFilters: Bool {
        severityFilter != .all || typeFilter != .all || timeframe != .hour24 || !searchText.isEmpty
    }

    var body: some View {
        ZStack {
            palette.screenBg.color
                .ignoresSafeArea()

            List {
                filterBarSection

                if let loadError {
                    Section {
                        VStack(alignment: .leading, spacing: 8) {
                            Label("Unable to Load Logs", systemImage: "exclamationmark.triangle.fill")
                                .font(QuackFont.headline())
                                .foregroundStyle(QuackTokens.Semantic.danger.color)
                            Text(loadError)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                            Button("Retry") {
                                Task { await loadLogs() }
                            }
                            .font(QuackFont.tabular(13, bold: true))
                            .foregroundStyle(palette.warmAccent.color)
                        }
                        .padding(.vertical, 4)
                    }
                    .listRowBackground(palette.panel.color)
                }

                if let response, selectedUnit != nil {
                    if response.items.isEmpty {
                        Section {
                            VStack(alignment: .center, spacing: 8) {
                                Image(systemName: "checkmark.circle")
                                    .font(.system(size: 26, weight: .semibold))
                                    .foregroundStyle(palette.idleInk.color)
                                Text("No Matching Events")
                                    .font(QuackFont.headline())
                                    .foregroundStyle(palette.inkWhite.color)
                                Text("No logs, traces, or wake events matched the current filters in \(timeframe.displayName.lowercased()).")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .multilineTextAlignment(.center)
                                if hasActiveFilters {
                                    Button("Reset Filters") {
                                        severityFilter = .all
                                        typeFilter = .all
                                        timeframe = .hour24
                                        searchText = ""
                                    }
                                    .font(QuackFont.tabular(13, bold: true))
                                    .foregroundStyle(palette.warmAccent.color)
                                    .padding(.top, 2)
                                }
                            }
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 20)
                        }
                        .listRowBackground(palette.panel.color)
                    } else {
                        Section {
                            ForEach(response.items) { item in
                                NavigationLink {
                                    DeviceLogDetailView(item: item, unitName: response.unitName)
                                        .environment(\.quackPalette, palette)
                                        .environment(\.quackStill, isStill)
                                } label: {
                                    logRow(item)
                                }
                            }
                        } footer: {
                            if response.truncated {
                                Text("Showing the newest \(response.items.count) of \(response.totalMatched) matching events.")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                        }
                        .listRowBackground(palette.panel.color)
                    }
                } else if isLoading {
                    Section {
                        HStack(spacing: 10) {
                            ProgressView()
                            Text("Loading logs from \(selectedUnit?.friendlyName ?? "display")…")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                        .padding(.vertical, 8)
                    }
                    .listRowBackground(palette.panel.color)
                } else if selectedUnit == nil {
                    Section {
                        Text("Connect to a display you own in this home to view its activity.")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                            .padding(.vertical, 6)
                    }
                    .listRowBackground(palette.panel.color)
                }
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .quackReadingColumn()
        }
        .navigationTitle("Activity Log")
        .navigationBarTitleDisplayMode(.large)
        .searchable(text: $searchText, placement: .navigationBarDrawer(displayMode: .automatic), prompt: "Search events, providers, models…")
        .refreshable {
            await loadLogs()
        }
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    Task { await loadLogs() }
                } label: {
                    if isLoading {
                        ProgressView().controlSize(.small)
                    } else {
                        Image(systemName: "arrow.clockwise")
                    }
                }
                .disabled(isLoading || selectedUnit == nil)
                .accessibilityLabel("Refresh logs")
            }
        }
        .onChange(of: filterTaskKey) { _, _ in
            response = nil
            loadError = nil
        }
        .task(id: filterTaskKey) {
            if !searchText.isEmpty {
                try? await Task.sleep(for: .milliseconds(220))
                guard !Task.isCancelled else { return }
            }
            await loadLogs()
        }
    }

    // MARK: - Filter Bar

    private var filterBarSection: some View {
        Section {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 10) {
                    if let unit = selectedUnit {
                        Menu {
                            ForEach(savedUnits) { candidate in
                                Button {
                                    selectedUnitId = candidate.id
                                } label: {
                                    if candidate.id == unit.id {
                                        Label(candidate.friendlyName, systemImage: "checkmark")
                                    } else {
                                        Text(candidate.friendlyName)
                                    }
                                }
                            }
                        } label: {
                            HStack {
                                Text(unit.friendlyName)
                                    .font(QuackFont.title())
                                    .foregroundStyle(palette.inkWhite.color)
                                    .multilineTextAlignment(.leading)
                                if savedUnits.count > 1 {
                                    Image(systemName: "chevron.up.chevron.down").font(QuackFont.caption())
                                }
                            }
                            .frame(minHeight: 44)
                        }
                        .disabled(savedUnits.count < 2)
                    }
                    Spacer(minLength: 0)
                    timeframeMenu
                }
                if let response { summaryHeader(for: response) }
                QuackSegmentedTrack(
                    items: [
                        QuackSegmentItem(id: DeviceLogSeverityFilter.all, label: "All"),
                        QuackSegmentItem(id: .warn, label: "Warnings"),
                        QuackSegmentItem(id: .error, label: "Errors")
                    ],
                    selection: severityFilter,
                    tone: .butter
                ) { severityFilter = $0 }
                DisclosureGroup {
                    ViewThatFits(in: .horizontal) {
                        HStack { severityMenu; typeMenu }
                        VStack(alignment: .leading) { severityMenu; typeMenu }
                    }
                    .padding(.vertical, 8)
                } label: {
                    Text(extraFiltersLabel).font(QuackFont.subheadline())
                }
                if hasActiveFilters {
                    Button("Clear filters") {
                        severityFilter = .all
                        typeFilter = .all
                        timeframe = .hour24
                        searchText = ""
                    }
                    .buttonStyle(.borderless)
                    .frame(minHeight: 44)
                }
            }
            .padding(.vertical, 6)
        }
        .listRowBackground(palette.panel.color)
    }

    private var extraFiltersLabel: String {
        var labels: [String] = []
        if ![.all, .warn, .error].contains(severityFilter) { labels.append(severityFilter.displayName) }
        if typeFilter != .all { labels.append(typeFilter.displayName) }
        return labels.isEmpty ? "More filters" : labels.joined(separator: " · ")
    }

    private var severityMenu: some View {
        let counts = response?.counts
        return Menu {
            ForEach(DeviceLogSeverityFilter.allCases) { option in
                Button {
                    severityFilter = option
                } label: {
                    let suffix = severityCountSuffix(for: option, counts: counts)
                    if option == severityFilter {
                        Label("\(option.displayName)\(suffix)", systemImage: "checkmark")
                    } else {
                        Text("\(option.displayName)\(suffix)")
                    }
                }
            }
        } label: {
            filterChipLabel(
                title: severityFilter.chipLabel,
                systemImage: "exclamationmark.triangle",
                active: severityFilter != .all,
                accentColor: severityFilter == .error ? QuackTokens.Semantic.danger.color : (severityFilter == .warnPlus || severityFilter == .warn ? QuackTokens.Semantic.warn.color : nil)
            )
        }
    }

    private var typeMenu: some View {
        let counts = response?.counts
        return Menu {
            ForEach(DeviceLogTypeFilter.allCases) { option in
                Button {
                    typeFilter = option
                } label: {
                    let suffix = typeCountSuffix(for: option, counts: counts)
                    if option == typeFilter {
                        Label("\(option.displayName)\(suffix)", systemImage: "checkmark")
                    } else {
                        Text("\(option.displayName)\(suffix)")
                    }
                }
            }
        } label: {
            filterChipLabel(
                title: typeFilter.chipLabel,
                systemImage: typeFilter.systemImage,
                active: typeFilter != .all
            )
        }
    }

    private var timeframeMenu: some View {
        Menu {
            ForEach(DeviceLogTimeframe.allCases) { option in
                Button {
                    timeframe = option
                } label: {
                    if option == timeframe {
                        Label(option.displayName, systemImage: "checkmark")
                    } else {
                        Text(option.displayName)
                    }
                }
            }
        } label: {
            filterChipLabel(
                title: timeframe.chipLabel,
                systemImage: "clock",
                active: timeframe != .hour24
            )
        }
    }

    private func filterChipLabel(
        title: String,
        systemImage: String,
        active: Bool,
        accentColor: Color? = nil
    ) -> some View {
        let defaultAccent = palette.warmAccent.color
        let accent = accentColor ?? defaultAccent
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
        return HStack(spacing: 5) {
            Image(systemName: systemImage)
                .font(.system(size: 11, weight: .semibold))
            Text(title)
                .font(QuackFont.tabular(12, bold: active))
                .lineLimit(1)
            Image(systemName: "chevron.down")
                .font(.system(size: 9, weight: .bold))
                .opacity(0.7)
        }
        .foregroundStyle(active ? accent : palette.inkWhite.color)
        .padding(.horizontal, 10)
        .frame(minHeight: 32)
        .background(active ? accent.opacity(0.14) : palette.panel.color, in: shape)
        .overlay(
            shape.strokeBorder(active ? accent.opacity(0.5) : palette.tileOutline.color, lineWidth: 1)
        )
    }

    private func severityCountSuffix(for option: DeviceLogSeverityFilter, counts: DeviceLogsCounts?) -> String {
        guard let counts else { return "" }
        switch option {
        case .all: return " (\(counts.totalInTimeframe))"
        case .error: return " (\(counts.count(for: .error)))"
        case .warnPlus: return " (\(counts.count(for: .error) + counts.count(for: .warn)))"
        case .warn: return " (\(counts.count(for: .warn)))"
        case .info: return " (\(counts.count(for: .info)))"
        case .debug: return " (\(counts.count(for: .debug)))"
        }
    }

    private func typeCountSuffix(for option: DeviceLogTypeFilter, counts: DeviceLogsCounts?) -> String {
        guard let counts else { return "" }
        switch option {
        case .all: return " (\(counts.totalInTimeframe))"
        case .log: return " (\(counts.count(for: .log)))"
        case .trace: return " (\(counts.count(for: .trace)))"
        case .wake: return " (\(counts.count(for: .wake)))"
        }
    }

    // MARK: - List Rows & Summary Header

    private func summaryHeader(for res: DeviceLogsResponse) -> some View {
        let errs = res.counts.count(for: .error)
        let warns = res.counts.count(for: .warn)
        let countLabel = (res.truncated || res.totalMatched > res.items.count)
            ? "\(res.items.count) of \(res.totalMatched) shown"
            : "\(res.totalMatched) shown"
        return HStack(spacing: 8) {
            Text(countLabel).font(QuackFont.caption())
            Spacer()
            if errs > 0 {
                Text("\(errs) \(errs == 1 ? "error" : "errors")")
                    .foregroundStyle(QuackTokens.Semantic.danger.color)
            }
            if warns > 0 {
                Text("\(warns) \(warns == 1 ? "warning" : "warnings")")
                    .foregroundStyle(QuackTokens.Semantic.warn.color)
            }
            if !res.gitSha.isEmpty && res.gitSha != "unknown" {
                Text(String(res.gitSha.prefix(7)))
                    .font(QuackFont.tabular(11, bold: false))
            }
        }
    }

    private func logRow(_ item: UnifiedDeviceLogItem) -> some View {
        HStack(alignment: .top, spacing: 11) {
            Image(systemName: item.severity.systemImage)
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(severityColor(item.severity))
                .frame(width: 22, height: 22)
                .padding(.top, 1)

            VStack(alignment: .leading, spacing: 4) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(item.title)
                        .font(QuackFont.body())
                        .foregroundStyle(palette.inkWhite.color)
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    Text(item.compactTimeLabel)
                        .font(QuackFont.tabular(11.5, bold: false))
                        .foregroundStyle(palette.idleInk.color)
                }

                if !item.summary.isEmpty {
                    Text(item.summary)
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                        .lineLimit(2)
                }

                HStack(spacing: 6) {
                    QuackStampBadge(
                        text: item.type.singularLabel,
                        color: typeBadgeColor(item.type)
                    )
                    if !item.category.isEmpty && item.category != item.type.rawValue {
                        QuackStampBadge(text: item.category)
                    }
                    if item.severity == .error || item.severity == .warn {
                        QuackStampBadge(
                            text: item.severity.shortLabel,
                            color: severityColor(item.severity)
                        )
                    }
                }
                .padding(.top, 1)
            }
        }
        .padding(.vertical, 3)
    }

    private func severityColor(_ severity: DeviceLogSeverity) -> Color {
        switch severity {
        case .error: QuackTokens.Semantic.danger.color
        case .warn: QuackTokens.Semantic.warn.color
        case .info: QuackTokens.Semantic.cool.color
        case .debug: palette.idleInk.color
        }
    }

    private func typeBadgeColor(_ type: DeviceLogEntryType) -> Color {
        switch type {
        case .trace: QuackTokens.Semantic.listeningCyan.color
        case .wake: QuackTokens.Semantic.ok.color
        case .log: palette.idleInk.color
        }
    }

    // MARK: - Fetch

    private func loadLogs() async {
        loadGeneration &+= 1
        let gen = loadGeneration
        let request = filterTaskKey
        guard let unit = selectedUnit else {
            response = nil
            loadError = nil
            isLoading = false
            return
        }
        isLoading = true
        let result = await coordinator.fetchDeviceLogs(
            unit: unit,
            severity: severityFilter,
            type: typeFilter,
            timeframe: timeframe,
            search: searchText,
            limit: 200
        )
        guard !Task.isCancelled, gen == loadGeneration, request == filterTaskKey else { return }
        isLoading = false
        switch result {
        case .success(let payload):
            response = payload
            loadError = nil
        case .failure(let err):
            loadError = err.localizedDescription
        }
    }
}

/// Native iOS drill-down inspector for a single daemon log, voice TurnTrace, or wake event.
struct DeviceLogDetailView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    let item: UnifiedDeviceLogItem
    let unitName: String
    @State private var copiedNotice = false

    var body: some View {
        ZStack {
            palette.screenBg.color
                .ignoresSafeArea()

            List {
                let steps = item.traceTimings
                if let first = steps.first(where: { $0.id == "first_audio_ms" })
                    ?? steps.first(where: { $0.id == "total_ms" }) ?? steps.first {
                    Section {
                        VStack(alignment: .leading, spacing: 7) {
                            Text(unitName.isEmpty ? item.fullTimestampLabel : "\(unitName) · \(item.fullTimestampLabel)")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                            Text(first.formattedDuration)
                                .font(QuackFont.largeTitle().monospacedDigit())
                            Text(first.id == "first_audio_ms" ? "First audio" : first.label)
                                .font(QuackFont.body())
                        }
                        .padding(.vertical, 8)
                    }
                    .listRowBackground(palette.panel.color)
                }
                let timings = steps
                if !timings.isEmpty {
                    let maxMs = max(1, timings.map(\.ms).max() ?? 1)
                    Section("Voice Turn Timings") {
                        ForEach(timings) { step in
                            VStack(alignment: .leading, spacing: 5) {
                                HStack {
                                    Text(step.label)
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.inkWhite.color)
                                    Spacer()
                                    Text(step.formattedDuration)
                                        .font(QuackFont.tabular(12, bold: true))
                                        .foregroundStyle(QuackTokens.Semantic.listeningCyan.color)
                                }
                                GeometryReader { geo in
                                    let ratio = min(1.0, max(0.04, Double(step.ms) / Double(maxMs)))
                                    let barShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.thumb, style: .continuous)
                                    ZStack(alignment: .leading) {
                                        barShape.fill(palette.trackBg.color)
                                        barShape
                                            .fill(QuackTokens.Semantic.listeningCyan.color.opacity(0.85))
                                            .frame(width: geo.size.width * ratio)
                                    }
                                }
                                .frame(height: 6)
                            }
                            .padding(.vertical, 2)
                        }
                    }
                    .listRowBackground(palette.panel.color)
                }

                Section("Overview") {
                    detailRow(label: "Title", value: item.title)
                    HStack {
                        Text("Severity")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Spacer()
                        Label(item.severity.displayName, systemImage: item.severity.systemImage)
                            .font(QuackFont.tabular(13, bold: true))
                            .foregroundStyle(severityColor(item.severity))
                    }
                    detailRow(label: "Type", value: item.type.displayName)
                    if !item.category.isEmpty {
                        detailRow(label: "Subsystem", value: item.category)
                    }
                    if !unitName.isEmpty {
                        detailRow(label: "Display", value: unitName)
                    }
                    detailRow(label: "Timestamp", value: item.fullTimestampLabel, monospaced: true)
                    if let event = item.event, !event.isEmpty {
                        detailRow(label: "Event", value: event, monospaced: true)
                    }
                    if !item.target.isEmpty {
                        detailRow(label: "Target", value: item.target, monospaced: true)
                    }
                }
                .listRowBackground(palette.panel.color)

                if !item.message.isEmpty {
                    Section("Message") {
                        Text(item.message)
                            .font(QuackFont.subheadline())
                            .foregroundStyle(palette.inkWhite.color)
                            .textSelection(.enabled)
                            .padding(.vertical, 2)
                    }
                    .listRowBackground(palette.panel.color)
                }

                let rows = item.sortedDetailRows
                if !rows.isEmpty {
                    DisclosureGroup("Event details") {
                        ForEach(rows) { row in
                            if row.isMultiline {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(row.key)
                                        .font(QuackFont.tabular(12, bold: true))
                                        .foregroundStyle(palette.idleInk.color)
                                    Text(row.value)
                                        .font(.system(size: 12, weight: .regular, design: .monospaced))
                                        .foregroundStyle(palette.inkWhite.color)
                                        .textSelection(.enabled)
                                }
                                .padding(.vertical, 2)
                            } else {
                                detailRow(label: row.key, value: row.value, monospaced: true)
                            }
                        }
                    }
                    .listRowBackground(palette.panel.color)
                }
                Section {
                    DisclosureGroup("Review before sharing") {
                        Text("Review the full event for personal details before copying or sharing.")
                            .font(QuackFont.subheadline())
                            .foregroundStyle(palette.idleInk.color)
                        Text(verbatim: item.prettyJSON)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .privacySensitive()
                        Button {
                            #if canImport(UIKit)
                            UIPasteboard.general.string = item.prettyJSON
                            #endif
                            copiedNotice = true
                            Task {
                                try? await Task.sleep(for: .seconds(1.6))
                                copiedNotice = false
                            }
                        } label: {
                            Label(copiedNotice ? "Copied" : "Copy JSON", systemImage: copiedNotice ? "checkmark" : "doc.on.doc")
                        }
                        .buttonStyle(.borderless)
                        ShareLink(item: item.prettyJSON) {
                            Label("Share entry", systemImage: "square.and.arrow.up")
                        }
                        .buttonStyle(.borderless)
                    }
                }
                .listRowBackground(palette.panel.color)
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .quackReadingColumn()
        }
        .navigationTitle(item.type.singularLabel)
        .navigationBarTitleDisplayMode(.inline)
    }

    private func detailRow(label: String, value: String, monospaced: Bool = false) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(label)
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
            Spacer(minLength: 8)
            Text(value)
                .font(monospaced ? QuackFont.tabular(12.5, bold: false) : QuackFont.subheadline())
                .foregroundStyle(palette.inkWhite.color)
                .multilineTextAlignment(.trailing)
                .textSelection(.enabled)
        }
    }

    private func severityColor(_ severity: DeviceLogSeverity) -> Color {
        switch severity {
        case .error: QuackTokens.Semantic.danger.color
        case .warn: QuackTokens.Semantic.warn.color
        case .info: QuackTokens.Semantic.cool.color
        case .debug: palette.idleInk.color
        }
    }
}
