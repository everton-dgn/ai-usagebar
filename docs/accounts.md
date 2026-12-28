# Contas e provedores

O AI Usage acompanha dados das fontes configuradas e de sessões que já existem
no computador. A detecção, a apresentação de consumo e a ativação de uma conta
são operações diferentes.

## O que a interface faz hoje

| Ação | Resultado |
| --- | --- |
| Detectar provedores | Procura fontes existentes e habilita os provedores reconhecidos |
| Atualizar | Consulta novamente os dados das entradas monitoradas |
| Personalizar ou ocultar | Muda a apresentação do cartão ou da barra |
| Trocar conta Claude ou Codex | Ativa uma conta já cadastrada e disponível para troca |
| Entrar de novo no Claude ou no Codex | Abre o login no perfil do Chrome da conta e atualiza a conta quando ele termina |

A interface ainda não oferece uma jornada completa de cadastro e login para
todos os provedores nem um formulário geral para chaves de API. Remover os
comandos antigos não cria esses recursos. As configurações existentes continuam
sendo usadas; contas novas que dependam desses recursos permanecem uma limitação
até sua implementação gráfica.

O Nous Research depende de uma credencial salva pela versão anterior do
AI Usage. A consulta e a renovação dessa sessão continuam disponíveis, mas
conectar uma conta Nous nova ainda exige uma jornada de login que não existe
na interface atual.

## Troca de contas

No painel, selecione uma conta Claude ou Codex disponível para ativação.
A ação afeta a sessão usada pela integração correspondente, portanto é diferente
de apenas selecionar um cartão para consultar seu consumo.

A troca acontece fora da thread da janela. O aplicativo espera o resultado,
recarrega a identidade e atualiza os dados para evitar atribuir a leitura de uma
conta a outra. Se houver erro, aguarde o resultado exibido antes de repetir a
operação. Um erro de recuperação precisa de investigação, não de repetição
contínua.

O filtro da barra **Só a conta em uso** altera quais itens aparecem. Ele
não cadastra nem ativa contas.

### Entrar de novo numa conta com a sessão expirada

Quando a sessão de uma conta do Claude Code ou do Codex expira, a barra mostra
um triângulo laranja no canto inferior direito do ícone do provedor.
Uma conta sem leitura salva aparece só com o ícone e o triângulo. A conta
padrão em que ninguém entrou ainda nunca leva o triângulo e só aparece na barra
quando não há outra para mostrar.

Há dois caminhos para o login, e os dois abrem a página no navegador:

- no painel, o botão **Entrar de novo**: no topo do painel que o clique no item da
  conta abre, e no cartão da conta no painel geral;
- na barra, o clique direito no item da conta, que mostra o nome do perfil do
  Chrome e permite escolher outro em **Entrar em outro perfil**.

O perfil vem, nesta ordem, do arquivo em que o aplicativo o guarda (uma linha
com a pasta do perfil, como `Profile 6`), do único perfil existente ou do único
perfil conectado ao Google com o e-mail da conta. O arquivo é `.chrome-profile`
na pasta da conta do Claude Code e, no Codex, `.auth.json.chrome-profile` ao
lado do `auth.json`, com o nome do arquivo de sessão da conta. Sem nenhum deles, o
aplicativo pergunta. O perfil escolhido fica nesse arquivo quando o login
termina. Sem o Chrome, a página abre no navegador padrão.

O macOS 27 impede que outros aplicativos leiam a pasta do Chrome e não pede
autorização. Enquanto isso vale, só o perfil guardado nesse arquivo
funciona: o menu não mostra o nome dele e oferece **Entrar pelo navegador
padrão**. Para escolher entre os perfis, use **Permitir a escolha do perfil do
Chrome…** e ligue **Google Chrome** em **Ajustes do Sistema > Privacidade e
Segurança > Arquivos e Pastas > AI Usage**. O aplicativo lê de lá só a lista de
perfis, com o nome e o e-mail de cada um.

Quem conduz o login é o próprio Claude Code ou Codex instalado no Mac; o
aplicativo não recebe a senha. O login acontece numa pasta separada, e o
aplicativo só guarda a sessão se ela estiver completa e for da mesma conta. Até
lá, a sessão anterior e a dos terminais ficam como estão. Se o navegador autorizar
outra conta, nada é gravado: o cartão avisa e mostra o e-mail com que o login foi
feito, quando o provedor o informa. O próximo clique pergunta o perfil, se o
aplicativo puder listar mais de um.

No Claude Code, essa pasta é `~/Library/Caches/ai-usagebar/claude-sign-in/anthropic@<conta>`,
com uma cópia do `settings.json` da conta e um item próprio no Chaves. O aplicativo
apaga os dois quando o login termina e, se for interrompido antes disso, no próximo
login da conta. A sessão aceita vai para o lugar em que o aplicativo lê a conta, sem
mexer nos logins de servidores MCP guardados ali. O cartão padrão só aceita a conta
dona da sessão em uso, mesmo que ela tenha saído no terminal; sem essa sessão, ou
se ela não informar a conta, aceita qualquer uma.

A espera termina em dez minutos, ou quando o aplicativo é fechado. Clicar de
novo abre outra página e abandona a anterior. O Codex aceita um login por vez.
Trocar a conta ativa não interrompe os logins em andamento, nem o do cartão
padrão: o lugar da sessão é decidido no fim, com a troca concluída. Durante uma troca, e até a leitura
seguinte, o aplicativo não começa outro login daquele provedor: o cartão pede para
tentar de novo.

O login renova contas já cadastradas. Cadastrar uma conta nova continua fora da
interface.

### De quem é cada sessão do Claude

A conta em uso é a dona da sessão guardada no item padrão do Chaves, lida do
identificador de conta que o Claude Code grava junto do token
(`claudeAiOauth.accountUuid`). O arquivo `~/.claude.json` não decide isso: toda
sessão aberta do Claude Code regrava esse arquivo, e ele já apontou uma conta
enquanto os terminais usavam outra. O aplicativo só escreve nele depois de uma
troca ou de um login da conta em uso.

Cada conta cadastrada guarda, na própria pasta, o registro
`.ai-usagebar-identity.json` com a conta a que o rótulo pertence. O registro é
criado uma vez, a partir da primeira identidade conhecida da pasta, e não muda
quando um login posterior naquela pasta é autorizado por outra conta no
navegador. O navegador escolhe qual conta assina o token; quem define a qual
rótulo o token pertence é o identificador gravado nele.

| Situação | O que acontece |
| --- | --- |
| A sessão em uso pertence a outra conta cadastrada | A troca guarda essa sessão na conta dona dela, nunca na que o arquivo apontava |
| Outra conta passa a ser a dos terminais | Só o login muda de lugar, com o que é da conta, como a autorização de controle remoto. Os servidores MCP conectados e os segredos de plugins ficam onde estão: os dos terminais nos terminais, os da pasta de cada conta na pasta dela |
| Uma sessão salva está na pasta de outra conta | Na próxima troca, ou no próximo login daquela pasta, ela volta para a conta dona, desde que essa conta esteja sem sessão. Também volta quando o lugar da dona guarda uma sessão antiga da conta em uso ou da que acabou de entrar. Os logins de servidores MCP ficam na pasta em que estavam |
| A conta em uso saiu no terminal, e a sessão que ficou não serve mais | A troca não grava essa sessão por cima de uma boa. Se a conta tiver outra sessão, na própria pasta, o cartão lê essa, a estrela some e ativar a conta leva a sessão para os terminais |
| A sessão salva de uma conta pertence a outra e não tem para onde ir | O cartão informa que a sessão é de outra conta, com o e-mail dela quando a pasta o tem, e não mostra consumo; a troca para essa conta é recusada |
| A sessão em uso não informa a conta | A estrela não aparece e a troca é cancelada, sem substituir essa sessão. Uma sessão salva na pasta errada ainda pode voltar para a conta dona |
| A sessão salva de uma conta não informa a conta | O cartão avisa e não mostra consumo; a troca para essa conta é recusada |
| Dois rótulos apontam a mesma conta | Nenhum dos dois é tratado como dono até a duplicidade ser desfeita |
| Um login novo é gravado enquanto o token anterior é renovado | O login novo fica no lugar, seja de outra conta ou da mesma; o cartão mostra a última leitura e lê o login novo na atualização seguinte |
| Uma conta cadastrada não tem identidade registrada nem login feito na própria pasta | O cartão informa **Conta sem identidade registrada** e não mostra consumo, mesmo com uma sessão salva |
| O Chaves nega a leitura da sessão de uma conta que não participa da troca | A troca entre as outras contas segue; o reparo daquela sessão fica para uma troca seguinte. A troca só é recusada se ela fosse gravar por cima da única cópia conhecida da sessão de outra conta |

Uma conta sem sessão própria precisa de um novo login: use **Entrar de novo** no
painel. Para um rótulo passar a representar outra conta, cadastre um rótulo
novo: o registro existente mantém o rótulo antigo na conta original. Se o
registro tiver sido criado a partir de um login já errado, feche o aplicativo,
entre na conta certa pelo Claude Code usando a pasta desse rótulo, remova o arquivo
`.ai-usagebar-identity.json` dessa pasta e só então abra o aplicativo de novo.
O registro é recriado com a identidade que a pasta tiver naquele momento, então
removê-lo antes do login certo recria o mesmo erro.

O Claude Code e o aplicativo não compartilham bloqueio. A proteção do login
novo cobre o que foi gravado até a conferência feita logo antes da regravação
do token; um login gravado no instante entre a conferência e a regravação ainda
é substituído. Uma troca que falha desfaz só a conta que ela tinha anotado em
`~/.claude.json` e mantém o que o Claude Code gravou nesse arquivo depois.

A renovação de token e a troca de conta usam o mesmo bloqueio. Uma troca pedida
enquanto um token é renovado espera essa renovação terminar, por até 30
segundos, com a estrela girando. As renovações seguintes esperam a troca.

Se uma operação de conta segurar esse bloqueio por mais tempo, por exemplo uma
troca parada num pedido de acesso do Chaves, os cartões das contas cadastradas
e dos perfis do aplicativo Claude Desktop seguem mostrando a última leitura.
Logo depois de abrir o aplicativo ainda não há leitura a mostrar, e o cartão
informa que as sessões estão em uso por outra operação. O cartão da sessão
padrão, sem conta cadastrada, mostra sempre esse aviso: a última leitura dele
pode ser da conta que está saindo.

Uma conta sem nenhuma sessão salva, no Chaves ou em arquivo, aparece como
**Sem sessão salva**, com o aviso de que precisa de uma sessão do Claude Code.

## Tipos de fonte

Os conectores podem aproveitar sessões de aplicativos, arquivos de autenticação
já existentes, Keychain ou configurações de chave. Manter esses conectores é
necessário para o monitoramento, inclusive quando a origem pertence a uma
ferramenta externa com interface de terminal. O AI Usage não oferece uma CLI
pública para operar esses dados.

Assinaturas e APIs de cobrança são fontes distintas. Por exemplo, Claude e
Anthropic API têm autenticação e métricas próprias. Um plano pago não garante
que toda API de administração esteja acessível com a mesma conta.

## Dados ausentes ou vencidos

O cabeçalho usa a identidade da própria conexão consultada. A descoberta é
automática quando a fonte autenticada fornece um e-mail válido:

| Provedor | Fonte de identidade |
| --- | --- |
| Claude | Identificador de conta gravado na própria sessão e registro da conta na pasta dela |
| Codex | Metadados da sessão local correspondente à conta |
| Kimi | Perfil `/coding/v1/me`, com o mesmo token usado na consulta de consumo |
| Antigravity | `userStatus.email` da sessão local; o fallback remoto não herda esse endereço |
| GitHub Copilot | Perfil GitHub; lista de e-mails somente quando o token já tem permissão, escolhendo o principal verificado |
| Cursor | Perfil `/api/auth/me`, com o mesmo cookie da consulta de consumo |
| Kiro | Campo opcional `userInfo.email` da resposta de uso |
| Nous Research | Campo opcional `user.email` da resposta de conta |

Quando o campo não está disponível, o painel mostra **E-mail indisponível nesta
conexão**. Isso também se aplica aos demais provedores. Uma chave de API pode
identificar uma organização, equipe ou projeto sem expor o e-mail de uma pessoa.
O aplicativo não preenche esse dado com o endereço de outra conta.

Na consulta real de 28/09/2026, os endpoints de consumo de Z.AI/GLM e MiniMax
responderam com sucesso e sem e-mail. A pesquisa de suas APIs públicas não
identificou um endpoint de perfil utilizável com essas mesmas chaves. Portanto,
a leitura do consumo funciona, mas a identificação dessas contas permanece
indisponível pela conexão atual.

A consulta de perfil é auxiliar: falhas ou ausência de e-mail não removem as
métricas de consumo. Os endereços obtidos por API ficam fora dos caches de
consumo em disco e são omitidos nos logs de depuração. A interface recebe apenas
a identificação validada, vinculada à entrada correspondente. Após reiniciar,
algumas fontes precisam da próxima resposta de uso para preencher o e-mail.
Copilot e Cursor devolvem o consumo em cache sem fazer uma nova consulta de
perfil. Nessa leitura, o endereço aparece apenas se já tiver sido validado para
a conexão atual durante a execução do aplicativo.

No Kimi, uma renovação de token feita pelo aplicativo mantém o consumo anterior
como fallback durante uma indisponibilidade. Essa continuidade fica em memória:
se o aplicativo reiniciar antes de obter uma nova leitura, o cache vinculado ao
token anterior não será reutilizado. Uma troca de credencial feita fora do
aplicativo também exige uma nova leitura.

1. Confira no aplicativo ou na página oficial do provedor se sua conta está ativa.
2. Volte ao AI Usage e use **Detectar provedores**, se a fonte ainda não aparecer.
3. Use **Atualizar** e confira a mensagem do cartão.

A detecção não substitui a autenticação. Se o método exigido ainda não tiver um
fluxo gráfico disponível, o aplicativo não consegue concluir a conexão por sua
interface atual.

Os tokens e as chaves não devem aparecer em capturas de tela, logs de suporte ou
fixtures. Para investigar um problema, registre a mensagem exibida e o nome do
provedor, sem copiar credenciais.
