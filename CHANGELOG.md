# Changelog

Mudanças do aplicativo visual para macOS com Apple Silicon.
O [histórico original](docs/history/CHANGELOG.original.md) foi preservado sem
reescrita. As referências a plataformas antigas pertencem àquele histórico.

## [Unreleased]

### Adicionado

- Login rápido para contas do Claude Code e do Codex com a sessão expirada. A
  barra mostra um triângulo laranja no canto do ícone do provedor, inclusive em
  conta sem leitura salva, que antes sumia. **Entrar de novo**, no painel ou no
  clique direito, abre a página no perfil do Chrome da conta e atualiza os dados
  quando o login termina. Se o navegador entrar com outra conta, a sessão não é
  gravada, nem na conta em uso nos terminais, e o cartão mostra o e-mail usado.
- Opções globais da barra no clique direito do ícone principal: janela, valor,
  cor, só a conta em uso e centralização. Janela, valor e cor escolhidos ali
  valem para todos os provedores e descartam as escolhas individuais.

### Alterado

- Quando a faixa central não cabe inteira na barra, ela mostra os primeiros
  provedores, na ordem dos cartões do painel, até onde houver espaço. Antes
  sumia toda, mesmo que faltassem poucos pontos.
- README com captura da barra de menus em uso, preferências visuais e lista
  completa dos 24 provedores, sem identificação pessoal nas imagens.
- Produto concentrado no aplicativo visual do macOS, com a interface existente.
- Frontend organizado em `frontend/`, separado dos arquivos antigos do Windows.
- README e guias separados por uso, contas, configuração, manutenção e testes.
- Capturas da interface atual no README, com contas e consumo demonstrativos.
- Validação completa em `make ci`, rodada no Mac antes de cada merge. A do GitHub
  só roda quando acionada à mão.

### Corrigido

- Trocar de conta do Claude Code não apaga mais uma sessão boa. Se a conta em uso
  tinha saído no terminal, a troca gravava o que restou desse login por cima da
  sessão guardada na pasta da conta. Agora essa sessão fica, aparece no cartão e
  pode ser ativada. A troca também deixa de ser recusada quando ninguém está
  conectado nos terminais.
- Trocar de conta do Claude Code não desconecta mais os servidores MCP dos
  terminais nem troca os segredos de plugins. Só o login muda de lugar, inclusive
  ao devolver uma sessão que estava na pasta de outra conta. Um servidor conectado
  antes desta versão, enquanto outra conta estava em uso, pode pedir um novo login,
  uma vez.
- A faixa central some em até dois décimos de segundo quando o ícone do AI Usage
  muda de lugar na barra. Em geral volta em menos de meio segundo, com uma leitura
  feita depois que ele parou. Antes ela esperava a leitura seguinte no lugar
  antigo, às vezes sobre os ícones que andaram junto.
- Um aplicativo congelado não prende mais a leitura da barra por três segundos.
  Quando um aplicativo com ícone falha três vezes seguidas, ou recusa a leitura,
  a faixa só continua se o macOS confirmar espaço livre antes dos ícones.
- A leitura dos ícones da barra gasta cerca de um terço da CPU: a lista de
  aplicativos abertos não é mais refeita a cada vez, e os processos sem interface
  são consultados com menos frequência.
- O macOS avisa quando a barra de menus se esconde ou passa a outro aplicativo.
  A faixa central reage na hora, e a pergunta que o AI Usage fazia a cada 150 ms
  passa a ser feita a cada 750 ms, só por garantia.
- Com o painel fechado, a atualização dos dados não deixa mais o aplicativo
  acordando cerca de 180 vezes por segundo. Vale do macOS 14 em diante.
- A faixa central volta a aparecer quando o ícone do AI Usage é o primeiro da
  barra e outro aplicativo não responde, ou quando um processo recusa a leitura
  de Acessibilidade, como o Chrome sem janela usado em automações. Nos dois
  casos o macOS precisa confirmar espaço livre antes dos ícones.
- A faixa central volta a exibir os provedores quando um aplicativo trava
  ao iniciar e o macOS confirma espaço livre antes dos ícones da barra.
- Quando um aplicativo cria o primeiro ícone na barra, a faixa central se ajusta
  em cerca de um segundo no macOS 27, no máximo dois nas medições. Antes levava
  até cinco, quase sempre escondida.
- A faixa central pisca menos quando um aplicativo demora a responder. Ela fica
  parada enquanto o sistema confirma que a barra está livre ao lado dos ícones.
  Antes, sumia na segunda falha seguida.
- A faixa central preserva a posição durante uma falha passageira na leitura
  dos ícones da barra. Aplicativos sem ícones são consultados com menos
  frequência para reduzir o uso de CPU.
- O painel aberto fica alinhado ao provedor enquanto a faixa couber na posição
  atual. A faixa aguarda uma leitura dos ícones da barra quando falta uma
  medida confiável.
- Fechar o painel ao voltar para o mesmo aplicativo mantém visível a faixa
  central dos provedores na barra de menus.
- A faixa central dos provedores se oculta em tela cheia e quando os menus
  do aplicativo não deixam espaço nem para o primeiro. Ela volta ao centro do
  espaço livre quando os indicadores cabem novamente.
- Na opção **Semanal**, a barra de menus mostra o consumo semanal geral do
  Claude. Em **Maior uso**, compara as cotas da conta. Limites por modelo,
  como Fable e Sonnet, continuam visíveis no painel.
- A conta Claude em uso passa a ser a dona da sessão guardada no Chaves, lida
  do identificador de conta gravado no próprio token. Antes valia o arquivo
  `~/.claude.json`, que as sessões abertas do Claude Code regravam: a estrela
  apontava uma conta enquanto os terminais usavam outra, e a troca seguinte
  guardava a sessão no rótulo errado e deixava a conta dona sem sessão.
- Cada conta Claude ganha um registro próprio da conta a que o rótulo pertence
  (`.ai-usagebar-identity.json`). Um login autorizado por outra conta no
  navegador não muda mais a conta do rótulo: a sessão volta para a conta dona
  na próxima troca ou o cartão avisa que ela é de outra conta, sem mostrar o
  consumo alheio.
- A renovação de token feita pelo aplicativo preserva o identificador de conta
  da sessão. Antes ele era apagado a cada renovação.
- A troca recusa guardar ou ativar uma sessão que não informa a conta e recusa
  ativar uma conta cuja sessão salva pertence a outra, com o motivo no cartão.
- A renovação de token das sessões do Claude Code passa a usar o mesmo bloqueio
  da troca de conta e não grava mais por cima de uma sessão que pertence a
  outra conta. Antes, uma renovação em andamento durante a troca podia deixar a
  conta escolhida sem sessão.
- A troca relê o arquivo `~/.claude.json` imediatamente antes de gravá-lo, para
  não descartar o que as sessões abertas do Claude Code gravaram no intervalo.
- A renovação de token preserva os campos da sessão que o aplicativo não usa,
  como a data de validade do login (`refreshTokenExpiresAt`). Antes, cada
  renovação apagava esses campos.
- A troca de conta espera uma renovação de token em andamento terminar, por
  até 30 segundos. Antes, desistia em 2 segundos com o aviso de acesso
  reservado.
- Conta Claude sem nenhuma sessão salva aparece como **Sem sessão salva** e
  mostra que precisa de uma sessão do Claude Code. Antes, o cartão dizia que
  não foi possível ler os arquivos locais.
- Uma troca de conta à espera do bloqueio passa à frente das renovações de
  token seguintes: elas entram numa fila atrás da troca. Antes, renovações em
  sequência podiam retomar o bloqueio e a troca esperava por todas.
- Um login novo da mesma conta, gravado enquanto o token anterior era
  renovado, deixa de ser substituído pelos tokens da renovação. A comparação
  usava só a conta; agora usa também o token de renovação lido no início.
- Uma sessão do Chaves que não pode ser lida, de uma conta que não participa
  da troca, não impede mais a troca entre as outras contas.
- Uma troca de conta que falha desfaz só a conta que tinha anotado em
  `~/.claude.json`. Antes regravava o arquivo inteiro e descartava o que o
  Claude Code tinha gravado nele depois.
- Um arquivo de sessão que não pode ser lido deixa de ser tratado como vazio
  na regravação do token.
- Conta cadastrada sem identidade registrada mostra **Conta sem identidade
  registrada** em vez do consumo da sessão que estiver na pasta dela.
- O cartão da sessão padrão mostra o e-mail da conta dona da sessão em uso, e
  não mais o do arquivo `~/.claude.json`. Quando a sessão muda durante uma
  renovação, esse cartão avisa em vez de mostrar a leitura anterior.
- Quando uma operação de conta segura o bloqueio das sessões por mais de 45
  segundos, os cartões das contas cadastradas e dos perfis do Claude Desktop
  mostram a última leitura, e o da sessão padrão avisa que as sessões estão em
  uso. Antes, todos mostravam um erro de conexão, embora a rede estivesse
  normal.
- Um login novo de outra conta, gravado enquanto o token anterior era
  renovado, não é substituído pelos tokens da renovação,
  no Chaves e também em arquivo de credenciais, e o cartão mostra a última
  leitura sem pedir outro login. Antes, o cartão pedia um novo login, e o
  arquivo de credenciais era regravado com os tokens antigos.
- Falha na troca de conta pela estrela do card mostra o motivo dentro do
  próprio card, nas vistas de lista e de abas. Antes, a estrela só ficava
  vermelha e o motivo aparecia apenas ao passar o cursor. Para uma conta sem
  sessão salva, o aviso informa que conectar contas ainda não está disponível
  na interface.

- Conta Claude salva com o mesmo rótulo no Claude Desktop e no Claude Code
  volta a mostrar o consumo real quando o servidor recusa a renovação do
  perfil do Desktop. Antes, o card ficava até 7 dias com a última leitura em
  cache, por exemplo 0%, e escondia o login do Claude Code. O card mantém a
  posição salva, e o Desktop volta a ser usado quando o perfil é recapturado.

- Leitura em cache após falha de atualização avisa embaixo dos medidores no
  painel da barra de menus, por exemplo "Sessão expirada", em vez de uma linha
  solta como "HTTP 400 · Refresh token expired". A recusa da renovação pelo
  servidor passa a ser classificada como sessão expirada.

- Conta nova de um provedor entra logo depois das outras contas dele no painel
  e na barra, em vez de ir para o fim da ordem salva.

- Reposicionamento automático da barra central após religar o monitor,
  retornar da suspensão ou mudar as telas, usando a posição atual do ícone
  nativo e novas tentativas enquanto a barra de menus termina de se acomodar.
- Identidade automática da conta transportada pelos conectores que fornecem
  e-mail autenticado, sem misturar contas nem gravar endereços no cache de uso.
- Indicação explícita quando a conexão não disponibiliza e-mail.
- Cache do Kimi vinculado à credencial e à região, para impedir que uma troca
  de conta reutilize o consumo da conexão anterior.
- Recuperação do consumo após falha de rede durante uma rotação de token do
  Kimi realizada pelo aplicativo, preservando o isolamento entre contas.
- Leitura do cache de consumo do Copilot e do Cursor sem aguardar a consulta
  opcional de perfil; o e-mail validado é mantido apenas em memória.
- Verificação da credencial Desktop antes de dar preferência a ela sobre uma
  conta configurada com o mesmo nome.
- Reconciliação segura do início automático após mudança da localização antiga
  para o bundle instalado, preservando a opção desligada.
- Proteção contra registrar cópias temporárias no início automático e backups
  do LaunchAgent em uma pasta persistente do aplicativo.
- Substituição do bundle com a lixeira nativa quando o comando `trash` não está
  disponível, preservando uma cópia do bundle anterior.
- Apresentação da tecla Command e tradução do detalhe de ritmo em português.
- Verificação de todas as tags com proveniência das divergências históricas,
  mantendo o changelog original intacto.
- Barra de provedores centralizada após a troca de aplicativo, mesmo quando os
  menus do app ativado ainda estão sendo montados ou levam até 1 s para
  responder, quando um app sem barra de menus própria fica em primeiro plano ou
  o dono da barra fecha, e logo após a concessão da Acessibilidade. Sem uma
  leitura dos menus, a barra fica no meio da tela, sem cobrir os ícones de
  status.
- Centralização sem travar a barra de menus por segundos quando outro app deixa
  de responder.
- Aviso de token renovado que não pôde ser salvo no Claude e no Codex sem
  pedir comando de terminal; a mensagem orienta um novo login no aplicativo
  do fornecedor e continua classificada como login expirado.
- Orientações de login do GitHub CLI e do Kiro CLI exibidas no cartão, em vez
  da frase genérica, sem deixar passar instruções de terminal.
- Falhas de login e de gravação de credenciais renovadas de todos os
  provedores classificadas como login expirado, com a orientação de cada
  fornecedor, em vez de "Couldn't update".
- Mensagens do Model Studio e do Antigravity sem comando de terminal nem
  edição do arquivo de configuração.
- `make bundle` não deixa mais uma pasta temporária vazia a cada build.
- O índice da documentação não aponta mais para planos fora do repositório.

### Removido

- Binários públicos de CLI/TUI e ações que abriam o terminal.
- Código interno que só esses binários e o widget usavam. O uso do aplicativo não
  muda.
- Interfaces e empacotamentos de outros sistemas.
- Publicação automática, integração com gerenciadores de pacotes e atualização
  baseada nos artefatos do projeto de origem.

### Preservado

- Conectores usados pelo painel, contas existentes, preferências e identidade
  do aplicativo.
- Licença original e histórico das versões anteriores.
