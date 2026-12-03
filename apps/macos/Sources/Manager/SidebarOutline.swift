import AppKit
import ManagerCore
import SwiftUI

// SwiftUI's List cannot drop rows from one ForEach into another, so the sidebar is an NSOutlineView.
struct SidebarOutline: NSViewRepresentable {
    @Binding var selection: Machine.ID?
    let library: Library
    let sessions: Sessions
    let editor: EditorRequest
    let onOpen: (Machine.ID) -> Void
    let onNewFolder: () -> Void

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeNSView(context: Context) -> NSScrollView {
        let outline = NSOutlineView()
        outline.headerView = nil
        outline.style = .sourceList
        outline.selectionHighlightStyle = .regular
        outline.usesAutomaticRowHeights = true
        outline.indentationPerLevel = 12
        outline.allowsEmptySelection = true
        outline.backgroundColor = .clear
        let column = NSTableColumn(identifier: .init("main"))
        outline.addTableColumn(column)
        outline.outlineTableColumn = column
        outline.dataSource = context.coordinator
        outline.delegate = context.coordinator
        outline.target = context.coordinator
        outline.doubleAction = #selector(Coordinator.doubleClicked)
        outline.registerForDraggedTypes([Coordinator.dragType])
        outline.setDraggingSourceOperationMask(.move, forLocal: true)
        outline.draggingDestinationFeedbackStyle = .sourceList

        let menu = NSMenu()
        menu.addItem(
            withTitle: "New Folder", action: #selector(Coordinator.newFolder), keyEquivalent: ""
        ).target = context.coordinator
        outline.menu = menu

        let scroll = NSScrollView()
        scroll.documentView = outline
        scroll.hasVerticalScroller = true
        scroll.drawsBackground = false
        scroll.automaticallyAdjustsContentInsets = true
        context.coordinator.outline = outline
        context.coordinator.reload()
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
        context.coordinator.parent = self
        context.coordinator.reloadIfNeeded()
        context.coordinator.showSelection()
    }

    @MainActor
    final class Coordinator: NSObject, NSOutlineViewDataSource, NSOutlineViewDelegate {
        static let dragType = NSPasteboard.PasteboardType("dev.pcslop.manager.sidebar-item")

        final class Node {
            let id: UUID
            let isFolder: Bool
            var children: [Node] = []

            init(id: UUID, isFolder: Bool) {
                self.id = id
                self.isFolder = isFolder
            }
        }

        var parent: SidebarOutline
        weak var outline: NSOutlineView?
        private var nodes: [Node] = []
        private var shownLayout: SidebarLayout?
        private var updating = false

        init(_ parent: SidebarOutline) {
            self.parent = parent
        }

        private var layout: SidebarLayout { parent.library.layout }

        func reloadIfNeeded() {
            if shownLayout != layout { reload() }
        }

        func reload() {
            guard let outline else { return }
            updating = true
            defer { updating = false }
            let old = Dictionary(uniqueKeysWithValues: allNodes.map { ($0.id, $0) })
            func node(_ id: UUID, folder: Bool) -> Node {
                if let n = old[id], n.isFolder == folder { return n }
                return Node(id: id, isFolder: folder)
            }
            nodes = layout.items.map { item in
                switch item {
                case .machine(let id): return node(id, folder: false)
                case .folder(let f):
                    let n = node(f.id, folder: true)
                    n.children = f.machines.map { node($0, folder: false) }
                    return n
                }
            }
            shownLayout = layout
            outline.reloadData()
            for n in nodes where n.isFolder {
                if layout.folder(n.id)?.isExpanded ?? true {
                    outline.expandItem(n)
                } else {
                    outline.collapseItem(n)
                }
            }
            showSelection()
        }

        func showSelection() {
            guard let outline else { return }
            let selected = parent.selection.flatMap { id in allNodes.first { $0.id == id } }
            let row = selected.map { outline.row(forItem: $0) } ?? -1
            guard row != outline.selectedRow else { return }
            updating = true
            defer { updating = false }
            if row >= 0 {
                outline.selectRowIndexes([row], byExtendingSelection: false)
            } else {
                outline.deselectAll(nil)
            }
        }

        private var allNodes: [Node] { nodes.flatMap { [$0] + $0.children } }

        func outlineView(_ outlineView: NSOutlineView, numberOfChildrenOfItem item: Any?) -> Int {
            (item as? Node)?.children.count ?? nodes.count
        }

        func outlineView(_ outlineView: NSOutlineView, child index: Int, ofItem item: Any?) -> Any {
            (item as? Node)?.children[index] ?? nodes[index]
        }

        func outlineView(_ outlineView: NSOutlineView, isItemExpandable item: Any) -> Bool {
            (item as? Node)?.isFolder ?? false
        }

        func outlineView(_ outlineView: NSOutlineView, viewFor tableColumn: NSTableColumn?, item: Any) -> NSView? {
            guard let node = item as? Node else { return nil }
            let row: AnyView =
                node.isFolder
                ? AnyView(FolderRowView(id: node.id))
                : AnyView(MachineRowView(id: node.id))
            let view = NSHostingView(
                rootView: row
                    .environment(parent.library)
                    .environment(parent.sessions)
                    .environment(parent.editor)
                    .padding(.vertical, 4))
            view.sizingOptions = [.intrinsicContentSize]
            return view
        }

        func outlineView(_ outlineView: NSOutlineView, shouldSelectItem item: Any) -> Bool {
            !((item as? Node)?.isFolder ?? true)
        }

        func outlineViewSelectionDidChange(_ notification: Notification) {
            guard !updating, let outline else { return }
            let node = outline.item(atRow: outline.selectedRow) as? Node
            let id = node.flatMap { $0.isFolder ? nil : $0.id }
            if parent.selection != id { parent.selection = id }
        }

        func outlineViewItemDidExpand(_ notification: Notification) {
            setExpanded(notification, true)
        }

        func outlineViewItemDidCollapse(_ notification: Notification) {
            setExpanded(notification, false)
        }

        private func setExpanded(_ notification: Notification, _ expanded: Bool) {
            guard !updating, let node = notification.userInfo?["NSObject"] as? Node else { return }
            parent.library.updateLayout { $0.setExpanded(expanded, folder: node.id) }
            shownLayout = parent.library.layout
        }

        @objc func doubleClicked() {
            guard let outline, let node = outline.item(atRow: outline.clickedRow) as? Node else { return }
            if node.isFolder {
                if outline.isItemExpanded(node) { outline.collapseItem(node) } else { outline.expandItem(node) }
            } else {
                parent.onOpen(node.id)
            }
        }

        @objc func newFolder() {
            parent.onNewFolder()
        }

        func outlineView(_ outlineView: NSOutlineView, pasteboardWriterForItem item: Any) -> NSPasteboardWriting? {
            guard let node = item as? Node else { return nil }
            let pb = NSPasteboardItem()
            pb.setString(node.id.uuidString, forType: Self.dragType)
            return pb
        }

        private func dragged(_ info: NSDraggingInfo) -> Node? {
            guard let item = info.draggingPasteboard.pasteboardItems?.first,
                let string = item.string(forType: Self.dragType),
                let id = UUID(uuidString: string)
            else { return nil }
            return allNodes.first { $0.id == id }
        }

        func outlineView(
            _ outlineView: NSOutlineView, validateDrop info: NSDraggingInfo, proposedItem item: Any?,
            proposedChildIndex index: Int
        ) -> NSDragOperation {
            guard let node = dragged(info) else { return [] }
            let target = item as? Node
            if let target, !target.isFolder {
                guard let owner = owner(of: target) else {
                    let i = nodes.firstIndex { $0 === target } ?? nodes.count
                    outlineView.setDropItem(nil, dropChildIndex: i)
                    return .move
                }
                if node.isFolder { return [] }
                let i = owner.children.firstIndex { $0 === target } ?? owner.children.count
                outlineView.setDropItem(owner, dropChildIndex: i)
                return .move
            }
            if node.isFolder {
                if target != nil {
                    let i = nodes.firstIndex { $0 === target } ?? nodes.count
                    outlineView.setDropItem(nil, dropChildIndex: index == NSOutlineViewDropOnItemIndex ? i : i + 1)
                }
                return .move
            }
            return .move
        }

        func outlineView(
            _ outlineView: NSOutlineView, acceptDrop info: NSDraggingInfo, item: Any?, childIndex index: Int
        ) -> Bool {
            guard let node = dragged(info) else { return false }
            let target = item as? Node
            parent.library.updateLayout { layout in
                if node.isFolder {
                    layout.moveFolder(node.id, to: index < 0 ? layout.items.count : index)
                } else if let target {
                    layout.insert([node.id], into: .folder(target.id), at: index < 0 ? .max : index)
                } else {
                    layout.insert([node.id], into: .top, at: index < 0 ? layout.items.count : index)
                }
            }
            reloadIfNeeded()
            return true
        }

        private func owner(of node: Node) -> Node? {
            nodes.first { $0.children.contains { $0 === node } }
        }
    }
}

private struct MachineRowView: View {
    let id: Machine.ID
    @Environment(Library.self) private var library

    var body: some View {
        if let machine = library.machine(id) {
            MachineRow(machine: machine)
                .contentShape(.rect)
                .contextMenu { MachineMenu(machine: machine) }
        }
    }
}

private struct FolderRowView: View {
    let id: SidebarFolder.ID
    @Environment(Library.self) private var library
    @Environment(EditorRequest.self) private var editor

    var body: some View {
        if let folder = library.layout.folder(id) {
            FolderRow(folder: folder)
                .contentShape(.rect)
                .contextMenu {
                    Button("Rename…", systemImage: "pencil") { editor.renamingFolder = folder.id }
                    Button("Remove Folder", systemImage: "folder.badge.minus") {
                        library.updateLayout { $0.removeFolder(folder.id) }
                    }
                }
        }
    }
}
