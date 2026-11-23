# docs

这个目录放写给人读的项目文档：设计说明、架构、使用指南、调研笔记这类长期资料。

不放在这里的：
- 写给 agent 读的说明，在 `.agents/AGENTS.md`。
- 项目简介、安装和运行方法，在根目录 `README.md`。
- `LICENSE`、`CHANGELOG.md` 这类约定放根目录的文件。

被取代的旧文档放 `docs/archive/`，开头写明被哪份文档取代。

项目记忆 `docs/memory/` 由 `project-memory-init` 建，建好后在这里补一行说明。

文档清单：

- `docs/architecture.md`：技术方案：分层怎么切、写数据的规则、窗口行为的取舍，代码里读不出来的约定。
- `docs/ui-spec.md`：界面实现规格：界面行为的唯一规格。
- `docs/roadmap.md`：路线图：1.0 冻结时没做完的切片，验收清单和已知缺口。
- `docs/media/`：README 用的截图和演示动图。
- `docs/memory/decisions.md`：追加式的技术决策记录，被推翻的决策新建一条并引用旧条目。
- `docs/memory/lessons.md`：踩过的坑和教训：代码里看不出的现象、根因、该怎么避免。
- `docs/memory/product.md`：一页产品摘要，冲突时以外层需求说明为准。
