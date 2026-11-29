//! 邮件全文阅读窗口：完整正文、收件账号和网页链接。
use crate::app::{App,Cmd};
use crate::mail_format::{self,Kind};
use eframe::egui::{self,Color32};

/// `**...**` 内的片段用粗体（HTML 的 strong/b），其余常规字重。
/// 没有标记时走普通 Label，保持原有换行与字形。
fn rich_label(ui:&mut egui::Ui,text:&str,size:f32,color:Color32,strong:bool,formatted:bool){
    if !formatted||!text.contains("**") {
        let mut label=egui::RichText::new(text.to_owned()).size(size).color(color);
        if strong{label=label.strong();}
        ui.add(egui::Label::new(label).selectable(true).wrap());
        return;
    }
    let mut job=egui::text::LayoutJob::default();
    job.wrap.max_width=ui.available_width();
    for (index,part) in text.split("**").enumerate(){
        if part.is_empty(){continue;}
        let bold=strong||index%2==1;
        job.append(part,0.0,egui::text::TextFormat{
            font_id:crate::theme::font(size,if bold{crate::theme::W::Bold}else{crate::theme::W::Regular}),
            color,..Default::default()
        });
    }
    ui.add(egui::Label::new(job).selectable(true).wrap());
}

/// 正文按块渲染：标题加粗放大、列表带符号缩进、引用变灰、分隔线画细线。
pub(crate) fn body_ui(ui:&mut egui::Ui,lines:&[mail_format::Line],base:f32){
    let scale=base/14.0;
    ui.spacing_mut().item_spacing.y=2.0*scale;
    ui.spacing_mut().indent=16.0*scale;
    for (index,line) in lines.iter().enumerate() {
        match line.kind {
            Kind::Title=>{
                ui.add_space(6.0*scale);
                rich_label(ui,&line.text,base+4.0*scale,Color32::WHITE,true,line.rich);
            },
            Kind::Heading=>{
                ui.add_space(8.0*scale);
                rich_label(ui,&line.text,base+2.0*scale,Color32::from_gray(248),true,line.rich);
            },
            Kind::Body=>rich_label(ui,&line.text,base,Color32::from_gray(232),false,line.rich),
            Kind::Bullet=>{
                ui.indent(("mail-bullet",index),|ui|{
                    rich_label(ui,&format!("•  {}",line.text),base,Color32::from_gray(232),false,line.rich);
                });
            },
            Kind::Numbered=>{
                // 序号已经在正文里，缩进对齐即可。
                ui.indent(("mail-numbered",index),|ui|{
                    rich_label(ui,&line.text,base,Color32::from_gray(232),false,line.rich);
                });
            },
            Kind::Quote=>{
                ui.add_space(3.0*scale);
                ui.indent(("mail-quote",index),|ui|{
                    rich_label(ui,&format!("│  {}",line.text),base-0.5*scale,Color32::from_gray(176),false,line.rich);
                });
            },
            Kind::Gap=>ui.add_space(7.0*scale),
            Kind::Divider=>{
                ui.add_space(5.0*scale);
                ui.separator();
                ui.add_space(5.0*scale);
            },
        }
    }
}

impl App {
    pub fn mail_reader_ui(&mut self,ctx:&egui::Context) {
        if !self.module_on(crate::app::MAIL_PAGE){return;}
        let Some(raw)=self.mail.reading.clone() else{return};
        let hidden=self.mail_code_hidden(&raw);
        let item=self.display_mail(&raw);
        let body=self.mail_body_lines(&item);
        let tkey=crate::mail_translate::key(&raw.account,raw.uid);
        let tr_loading=self.mail.translate.is_loading(&tkey);
        let tr_active=(!hidden).then(||self.mail.translate.active_translation(&tkey).cloned()).flatten();
        let tr_err=(!hidden).then(||self.mail.translate.error_of(&tkey).map(str::to_owned)).flatten();
        let mut reveal=false;
        let mut do_translate=false;
        let mut do_retranslate=false;
        let focus=std::mem::take(&mut self.mail.reader_focus);
        let (mut close,mut link)=(false,None);
        let mut toggle=None;
        let mut action=None;
        let folder=if self.mail.manage.reader_trash{crate::mail_manage::Folder::Trash}else{crate::mail_manage::Folder::Inbox};
        let ready=self.mail_reader_ready(&raw,folder);
        let seen=self.mail_seen(&raw,folder)==Some(true);
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("daozai-mail-reader"),
            egui::ViewportBuilder::default().with_title(crate::tr!("邮件全文 · 岛仔", "Email · Daozai")).with_inner_size([700.0,620.0]).with_min_inner_size([500.0,380.0]),|ctx,_|{
            if focus{ctx.send_viewport_cmd(egui::ViewportCommand::Focus);}
            close=ctx.input(|i|i.viewport().close_requested());
            if raw.code.is_some(){ctx.request_repaint_after(std::time::Duration::from_secs(1));}
            if tr_loading{ctx.request_repaint_after(std::time::Duration::from_millis(120));}
            egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::from_rgb(25,25,27)).inner_margin(22)).show(ctx,|ui|{
                ui.spacing_mut().item_spacing.y=8.0;
                let shown_subject=tr_active.as_ref().map(|t|t.subject.as_str()).unwrap_or(item.subject.as_str());
                ui.add(egui::Label::new(egui::RichText::new(shown_subject).size(20.0).strong().color(Color32::WHITE)).wrap());
                egui::Grid::new("mail-reader-meta").spacing([12.0,5.0]).show(ui,|ui|{
                    for (label,text) in [(crate::tr!("发件人", "From"),&item.from),(crate::tr!("收件邮箱", "To"),&item.account),(crate::tr!("时间", "Time"),&item.time)]{
                        ui.label(egui::RichText::new(label).color(Color32::from_gray(160)));
                        ui.label(egui::RichText::new(text).color(Color32::from_gray(220)));ui.end_row();
                    }
                });
                ui.horizontal(|ui|{
                    if folder==crate::mail_manage::Folder::Trash{
                        if ui.add_enabled(ready,egui::Button::new(crate::tr!("恢复到收件箱", "Restore to inbox"))).clicked(){action=Some(crate::mail_manage::Action::Move{uid:raw.uid});}
                    }else{
                        if ui.add_enabled(ready,egui::Button::new(if seen{crate::tr!("标为未读", "Mark unread")}else{crate::tr!("标为已读", "Mark read")})).clicked(){action=Some(crate::mail_manage::Action::Read{uid:raw.uid,seen:!seen});}
                        if ui.add_enabled(ready,egui::Button::new(crate::tr!("移到回收站", "Move to trash"))).clicked(){action=Some(crate::mail_manage::Action::Move{uid:raw.uid});}
                    }
                    let tr_btn_text=if tr_loading{crate::tr!("翻译中…", "Translating…")}else if tr_active.is_some(){crate::tr!("显示原文", "Show original")}else{crate::tr!("一键翻译", "Translate")};
                    let tr_fill=if tr_active.is_some(){Color32::from_rgb(36,92,62)}else{Color32::from_rgb(38,86,156)};
                    let tr_btn=egui::Button::new(egui::RichText::new(tr_btn_text).color(Color32::WHITE)).fill(tr_fill);
                    if ui.add_enabled(!hidden&&!tr_loading,tr_btn).clicked(){do_translate=true;}
                    if !hidden&&!tr_loading&&(tr_active.is_some()||tr_err.is_some()){
                        if ui.button(crate::tr!("重译", "Retry")).clicked(){do_retranslate=true;}
                    }
                    if let Some(tr)=&tr_active{
                        ui.label(egui::RichText::new(crate::tr!("已翻译 · {}", "Translated · {}";tr.engine)).size(11.0).color(Color32::from_rgb(122,214,152)));
                    }else if !self.mail.manage.message.is_empty(){ui.label(egui::RichText::new(&self.mail.manage.message).size(11.0).color(Color32::from_gray(160)));}
                    else if let Some(err)=&tr_err{ui.label(egui::RichText::new(err).size(11.0).color(Color32::from_rgb(245,115,115)));}
                });
                if let Some(event)=&item.meeting {
                    ui.horizontal_wrapped(|ui|{
                        ui.label(crate::tr!("日程 · {} · {}", "Event · {} · {}";event.at,event.title));
                        if ui.button(if self.mail_event_ignored(event){crate::tr!("恢复日程", "Restore event")}else{crate::tr!("忽略日程", "Dismiss event")}).clicked(){toggle=Some(event.clone());}
                    });
                }
                if hidden {
                    ui.label(crate::tr!("验证码已隐藏，不代表验证码失效；相关链接也暂时隐藏。", "Verification codes and related links are hidden. Code validity is unchanged."));
                    reveal=ui.button(crate::tr!("主动查看验证码与正文 15 秒", "Show code and email for 15 seconds")).clicked();
                }
                ui.separator();
                ui.label(egui::RichText::new(crate::tr!("鼠标滚轮或拖动右侧滚动条查看全文", "Scroll or drag the scrollbar to read the full message")).size(11.5).color(Color32::from_gray(160)));
                ui.style_mut().spacing.scroll.floating=false;
                let shown_body:&[mail_format::Line]=tr_active.as_ref().map(|t|t.body.as_slice()).unwrap_or(body.as_slice());
                egui::ScrollArea::vertical().id_salt(("mail-reader-body",&item.account,item.uid)).auto_shrink([false,false]).show(ui,|ui|{
                    if shown_body.is_empty(){
                        ui.label(egui::RichText::new(crate::tr!("（这封邮件没有正文）", "(This message has no body)")).size(14.0).color(Color32::from_gray(200)));
                    }else{
                        body_ui(ui,shown_body,14.0);
                    }
                    if !item.links.is_empty(){
                        ui.add_space(12.0);ui.separator();ui.label(egui::RichText::new(crate::tr!("邮件中的链接", "Links in this email")).strong());
                        for target in &item.links{
                            if ui.link(&target.label).on_hover_text(&target.url).clicked(){link=Some(target.url.clone());}
                        }
                    }
                });
            });
        });
        if do_retranslate&&!hidden&&!tr_loading{self.mail_retranslate(&raw,None);ctx.request_repaint();}
        else if do_translate&&!hidden&&!tr_loading{self.mail_toggle_translate(&raw,None);ctx.request_repaint();}
        if let Some(action)=action.filter(|_|self.mail_reader_ready(&raw,folder)){self.mail_manage_request(Some(&raw.account),folder,action);ctx.request_repaint();}
        if reveal{self.reveal_mail_code(&raw);ctx.request_repaint();}
        if let Some(event)=toggle{self.toggle_mail_event(&event);}
        if close{self.mail.reading=None;}
        if let Some(url)=link{self.pending.push(Cmd::OpenUrl(url));ctx.request_repaint();}
    }
}
